//! The reference answers a bundle ships (`reference.json`), and how a device's answers compare
//! with them. `edgee reflex check` and the GPU runtime run the same comparison, so a device's
//! verdict means the same wherever it was tried.

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{Bundle, DType};

/// `reference.json`: messages, and exchanges for the questions that read one (bundles since
/// reflex-lite 0.2.1), with the exported model's layout and float32 answers.
#[derive(Deserialize)]
pub struct Reference {
    samples: Vec<Sample>,
    #[serde(default)]
    exchanges: Vec<Sample>,
}

#[derive(Deserialize)]
pub struct Sample {
    text: String,
    #[serde(default)]
    previous: Option<String>,
    #[serde(default)]
    reply: Option<String>,
    input_ids: Vec<u32>,
    position_ids: Vec<u32>,
    readouts: Vec<u32>,
    groups: Vec<usize>,
    float32_cpu: Vec<Vec<f32>>,
}

impl Reference {
    pub fn read(dir: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(dir.join("reference.json"))
            .context("Reading reference.json")?;
        serde_json::from_str(&text).context("Reading reference.json")
    }

    /// Every reference message, each with whether it is an exchange.
    pub fn all(&self) -> Vec<(bool, &Sample)> {
        let messages = self.samples.iter().map(|s| (false, s));
        messages
            .chain(self.exchanges.iter().map(|s| (true, s)))
            .collect()
    }

    /// Three messages and an exchange: enough to see a slow device is right and how fast it is.
    pub fn few(&self) -> Vec<(bool, &Sample)> {
        let messages = self.samples.iter().take(3).map(|s| (false, s));
        messages
            .chain(self.exchanges.iter().take(1).map(|s| (true, s)))
            .collect()
    }

    /// The first `n` messages, no exchange.
    pub fn first(&self, n: usize) -> Vec<(bool, &Sample)> {
        self.samples.iter().take(n).map(|s| (false, s)).collect()
    }
}

/// How a device answered the reference messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub samples: usize,
    /// Messages laid out unlike the training.
    pub mismatched: usize,
    /// The largest difference from the exported model's float32 answers.
    pub worst: f32,
    /// Questions whose top answer is the exported model's, of all asked.
    pub picks: usize,
    pub total_picks: usize,
    /// How far apart the precision may land: rounding for float32, every layer's for 16 bits.
    pub tolerance: f32,
    /// One row per message, in order.
    pub results: Vec<SampleResult>,
}

/// One reference message's outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleResult {
    pub tokens: usize,
    pub same_layout: bool,
    pub gap: f32,
    pub same_picks: usize,
    pub picks: usize,
    pub ms: f64,
    pub exchange: bool,
}

impl Evaluation {
    /// Laid out as trained, and within the precision's error of the exported answers (any pick
    /// that differs then is a near tie).
    pub fn correct(&self) -> bool {
        self.mismatched == 0 && self.worst <= self.tolerance
    }

    /// The messages' (tokens, ms), exchanges left out.
    fn timings(&self) -> impl Iterator<Item = (usize, f64)> + '_ {
        self.results
            .iter()
            .filter(|r| !r.exchange)
            .map(|r| (r.tokens, r.ms))
    }

    /// The median message under 1,000 tokens: (tokens, seconds).
    pub fn typical(&self) -> Option<(usize, f64)> {
        let mut short: Vec<(usize, f64)> = self.timings().filter(|(n, _)| *n < 1000).collect();
        short.sort_by(|a, b| a.1.total_cmp(&b.1));
        short.get(short.len() / 2).map(|&(n, ms)| (n, ms / 1000.0))
    }

    /// The longest message, if one is over 1,000 tokens: (tokens, seconds).
    pub fn long(&self) -> Option<(usize, f64)> {
        self.timings()
            .filter(|(n, _)| *n >= 1000)
            .max_by_key(|(n, _)| *n)
            .map(|(n, ms)| (n, ms / 1000.0))
    }
}

/// Answers each sample and compares with the exported model: the layout exactly, the
/// probabilities to the precision's error.
pub fn evaluate(bundle: &Bundle, samples: &[(bool, &Sample)], dtype: DType) -> Result<Evaluation> {
    let mut e = Evaluation {
        samples: samples.len(),
        mismatched: 0,
        worst: 0.0,
        picks: 0,
        total_picks: 0,
        tolerance: if dtype == DType::F32 { 1e-3 } else { 5e-2 },
        results: Vec::with_capacity(samples.len()),
    };
    for (is_exchange, sample) in samples {
        let encoded = if *is_exchange {
            bundle.encode_exchange(
                sample.previous.as_deref(),
                sample.reply.as_deref(),
                &sample.text,
            )?
        } else {
            bundle.encode(&sample.text)?
        };
        let same_layout = encoded.input_ids == sample.input_ids
            && encoded.position_ids == sample.position_ids
            && encoded.readouts == sample.readouts
            && encoded.groups == sample.groups;
        if !same_layout {
            e.mismatched += 1;
        }
        let started = Instant::now();
        let p = bundle.probabilities(&encoded)?;
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let gap = max_diff(&p, &sample.float32_cpu);
        e.worst = e.worst.max(gap);
        let same = p
            .iter()
            .zip(&sample.float32_cpu)
            .filter(|(mine, theirs)| argmax(mine) == argmax(theirs))
            .count();
        e.picks += same;
        e.total_picks += p.len();
        e.results.push(SampleResult {
            tokens: encoded.len(),
            same_layout,
            gap,
            same_picks: same,
            picks: p.len(),
            ms,
            exchange: *is_exchange,
        });
    }
    Ok(e)
}

fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| x.iter().zip(y).map(|(p, q)| (p - q).abs()))
        .fold(0.0, f32::max)
}

fn argmax(p: &[f32]) -> usize {
    (0..p.len())
        .max_by(|&a, &b| p[a].total_cmp(&p[b]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(tokens: usize, ms: f64, exchange: bool) -> SampleResult {
        SampleResult {
            tokens,
            same_layout: true,
            gap: 0.0,
            same_picks: 1,
            picks: 1,
            ms,
            exchange,
        }
    }

    #[test]
    fn speeds_leave_exchanges_out_and_split_long_messages() {
        let e = Evaluation {
            samples: 5,
            mismatched: 0,
            worst: 0.01,
            picks: 5,
            total_picks: 5,
            tolerance: 0.05,
            results: vec![
                result(100, 200.0, false),
                result(300, 400.0, false),
                result(200, 300.0, false),
                result(1500, 900.0, false),
                result(50, 9_999.0, true),
            ],
        };
        assert!(e.correct());
        assert_eq!(e.typical(), Some((200, 0.3)));
        assert_eq!(e.long(), Some((1500, 0.9)));
        let json = serde_json::to_string(&e).unwrap();
        let back: Evaluation = serde_json::from_str(&json).unwrap();
        assert_eq!(back.results.len(), 5);
    }

    #[test]
    fn a_gap_past_the_precision_or_another_layout_is_wrong() {
        let mut e = Evaluation {
            samples: 1,
            mismatched: 0,
            worst: 0.2,
            picks: 1,
            total_picks: 1,
            tolerance: 0.05,
            results: vec![result(10, 1.0, false)],
        };
        assert!(!e.correct());
        e.worst = 0.0;
        e.mismatched = 1;
        assert!(!e.correct());
    }

    #[test]
    fn the_largest_gap_and_the_top_answer_are_read_per_question() {
        assert!((max_diff(&[vec![0.1, 0.9]], &[vec![0.2, 0.7]]) - 0.2).abs() < 1e-6);
        assert_eq!(argmax(&[0.1, 0.7, 0.2]), 1);
    }
}
