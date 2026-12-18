//! The decision head: a question's readout and its candidates' in, one logit per
//! candidate out. Mirrors `DecisionHead` in `reflex/src/reflex/model.py`: a layer norm and a
//! projection, a learnt marker on the question, PyTorch `TransformerEncoderLayer`s
//! (pre-norm, exact GELU, no positions) and a shared scorer of each candidate against the
//! question. Runs in float32.

use anyhow::Result;
use candle_core::{Module, Tensor};
use candle_nn::{LayerNorm, Linear, VarBuilder};
use serde::Deserialize;

/// PyTorch's default `LayerNorm` epsilon.
const EPS: f64 = 1e-5;

/// The head's shape, from the bundle's manifest.
#[derive(Debug, Clone, Deserialize)]
pub struct HeadConfig {
    pub hidden: usize,
    pub width: usize,
    pub layers: usize,
    pub heads: usize,
    pub feedforward: usize,
}

/// One `nn.TransformerEncoderLayer(norm_first=True, activation="gelu")`.
struct EncoderLayer {
    in_proj: Linear,
    out_proj: Linear,
    norm1: LayerNorm,
    norm2: LayerNorm,
    linear1: Linear,
    linear2: Linear,
    heads: usize,
}

impl EncoderLayer {
    fn new(cfg: &HeadConfig, vb: VarBuilder) -> Result<Self> {
        let w = cfg.width;
        let attn = vb.pp("self_attn");
        let in_proj = Linear::new(
            attn.get((3 * w, w), "in_proj_weight")?,
            Some(attn.get(3 * w, "in_proj_bias")?),
        );
        Ok(Self {
            in_proj,
            out_proj: candle_nn::linear(w, w, attn.pp("out_proj"))?,
            norm1: candle_nn::layer_norm(w, EPS, vb.pp("norm1"))?,
            norm2: candle_nn::layer_norm(w, EPS, vb.pp("norm2"))?,
            linear1: candle_nn::linear(w, cfg.feedforward, vb.pp("linear1"))?,
            linear2: candle_nn::linear(cfg.feedforward, w, vb.pp("linear2"))?,
            heads: cfg.heads,
        })
    }

    /// `x` is `(N, width)`.
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let x = (x + self.attend(&self.norm1.forward(x)?)?)?;
        let fed = self
            .linear2
            .forward(&self.linear1.forward(&self.norm2.forward(&x)?)?.gelu_erf()?)?;
        Ok((x + fed)?)
    }

    fn attend(&self, x: &Tensor) -> Result<Tensor> {
        let (n, w) = x.dims2()?;
        let d = w / self.heads;
        let qkv = self.in_proj.forward(x)?;
        // (heads, N, d) each
        let split = |i: usize| -> Result<Tensor> {
            Ok(qkv
                .narrow(1, i * w, w)?
                .reshape((n, self.heads, d))?
                .transpose(0, 1)?
                .contiguous()?)
        };
        let (q, k, v) = (split(0)?, split(1)?, split(2)?);
        let scores = (q.matmul(&k.transpose(1, 2)?.contiguous()?)? / (d as f64).sqrt())?;
        let out = candle_nn::ops::softmax_last_dim(&scores)?.matmul(&v)?;
        let out = out.transpose(0, 1)?.contiguous()?.reshape((n, w))?;
        Ok(self.out_proj.forward(&out)?)
    }
}

pub struct Head {
    norm: LayerNorm,
    project: Linear,
    question_role: Tensor,
    layers: Vec<EncoderLayer>,
    score_norm: LayerNorm,
    score_hidden: Linear,
    score_out: Linear,
}

impl Head {
    pub fn new(cfg: &HeadConfig, vb: VarBuilder) -> Result<Self> {
        let w = cfg.width;
        let layers = (0..cfg.layers)
            .map(|i| EncoderLayer::new(cfg, vb.pp(format!("interact.layers.{i}"))))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            norm: candle_nn::layer_norm(cfg.hidden, EPS, vb.pp("norm"))?,
            project: candle_nn::linear(cfg.hidden, w, vb.pp("project"))?,
            question_role: vb.get(w, "question_role")?,
            layers,
            score_norm: candle_nn::layer_norm(2 * w, EPS, vb.pp("score.0"))?,
            score_hidden: candle_nn::linear(2 * w, w, vb.pp("score.1"))?,
            score_out: candle_nn::linear(w, 1, vb.pp("score.3"))?,
        })
    }

    /// `(1 + K, hidden)` readouts, the question first, to `K` logits.
    pub fn forward(&self, readouts: &Tensor) -> Result<Tensor> {
        let x = self.project.forward(&self.norm.forward(readouts)?)?;
        let k = x.dim(0)? - 1;
        let question = x.narrow(0, 0, 1)?.broadcast_add(&self.question_role)?;
        let mut x = Tensor::cat(&[&question, &x.narrow(0, 1, k)?], 0)?;
        for layer in &self.layers {
            x = layer.forward(&x)?;
        }
        let question = x.narrow(0, 0, 1)?.broadcast_as((k, x.dim(1)?))?;
        let pairs = Tensor::cat(&[&x.narrow(0, 1, k)?, &question.contiguous()?], 1)?;
        let hidden = self
            .score_hidden
            .forward(&self.score_norm.forward(&pairs)?)?
            .gelu_erf()?;
        Ok(self.score_out.forward(&hidden)?.squeeze(1)?)
    }
}
