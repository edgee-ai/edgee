//! A message and its questions as one sequence: the shared message, then each question
//! as a branch after it, then each candidate answer as a branch after its question.
//!
//! A part attends to the parts above it and to itself, causally, never to its siblings,
//! and its positions start where the part above it ends: every branch reads as if it
//! were alone, in one forward pass. Mirrors `reflex/src/reflex/model.py` (`tree`), the
//! layout the bundle's model was trained on.

use std::fmt;

#[derive(Debug)]
pub(crate) struct PassTooLong {
    pub tokens: usize,
    pub limit: usize,
}

impl fmt::Display for PassTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Inference pass needs {} tokens, exceeding the limit of {}.",
            self.tokens, self.limit
        )
    }
}

impl std::error::Error for PassTooLong {}

/// The token layout of one message with its questions.
#[derive(Debug, Clone, PartialEq)]
pub struct Encoded {
    pub input_ids: Vec<u32>,
    pub position_ids: Vec<u32>,
    /// Row-major `len × len`: may token `i` attend to token `j`?
    pub allowed: Vec<bool>,
    /// Per question in turn: its readout, then each candidate's (`1 + K` each).
    pub readouts: Vec<u32>,
    /// `1 + K` for each question: how to split the readouts.
    pub groups: Vec<usize>,
}

impl Encoded {
    pub fn len(&self) -> usize {
        self.input_ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.input_ids.is_empty()
    }
}

/// One question's token ids and its candidates', each already ending in the readout token.
pub type Question = (Vec<u32>, Vec<Vec<u32>>);

/// The layout of the shared message's tokens and each question's.
pub(super) fn tree(
    shared: Vec<u32>,
    questions: Vec<Question>,
    max_tokens: Option<usize>,
) -> Result<Encoded, PassTooLong> {
    // Each part: its token ids, its first position, and the parts above it.
    let shared_len = shared.len();
    let mut parts: Vec<(Vec<u32>, usize, Vec<usize>)> = vec![(shared, 0, Vec::new())];
    let mut read: Vec<std::ops::Range<usize>> = Vec::new();
    for (question, branches) in questions {
        let asked = parts.len();
        let question_len = question.len();
        parts.push((question, shared_len, vec![0]));
        for branch in branches {
            parts.push((branch, shared_len + question_len, vec![0, asked]));
        }
        read.push(asked..parts.len());
    }

    let mut starts = vec![0usize];
    for (ids, _, _) in &parts {
        starts.push(starts.last().unwrap() + ids.len());
    }
    let len = *starts.last().unwrap();
    // Count the actual branches before allocating the quadratic attention mask.
    if let Some(limit) = max_tokens.filter(|limit| len > *limit) {
        return Err(PassTooLong { tokens: len, limit });
    }
    let mut allowed = vec![false; len * len];
    let mut position_ids = Vec::with_capacity(len);
    for (i, (ids, first, above)) in parts.iter().enumerate() {
        let (start, end) = (starts[i], starts[i + 1]);
        for row in start..end {
            for &j in above {
                allowed[row * len + starts[j]..row * len + starts[j + 1]].fill(true);
            }
            // Causal within the part itself.
            allowed[row * len + start..=row * len + row].fill(true);
        }
        position_ids.extend((*first..*first + ids.len()).map(|p| p as u32));
    }
    Ok(Encoded {
        input_ids: parts
            .iter()
            .flat_map(|(ids, _, _)| ids.iter().copied())
            .collect(),
        position_ids,
        allowed,
        readouts: read
            .iter()
            .flat_map(|range| range.clone().map(|i| (starts[i + 1] - 1) as u32))
            .collect(),
        groups: read.iter().map(|range| range.len()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Message [1, 2], one question [3, 9] with candidates [4, 9] and [5, 6, 9].
    fn one_question() -> Encoded {
        tree(
            vec![1, 2],
            vec![(vec![3, 9], vec![vec![4, 9], vec![5, 6, 9]])],
            None,
        )
        .unwrap()
    }

    #[test]
    fn pass_limit_includes_the_shared_input_questions_and_candidates() {
        let questions = vec![(vec![3, 9], vec![vec![4, 9], vec![5, 6, 9]])];
        assert_eq!(
            tree(vec![1, 2], questions.clone(), Some(9)).unwrap(),
            one_question()
        );
        let err = tree(vec![1, 2], questions, Some(8)).unwrap_err();
        assert_eq!((err.tokens, err.limit), (9, 8));
    }

    fn sees(e: &Encoded, i: usize, j: usize) -> bool {
        e.allowed[i * e.len() + j]
    }

    #[test]
    fn a_branch_sees_the_message_its_question_and_itself_only() {
        let e = one_question();
        assert_eq!(e.input_ids, [1, 2, 3, 9, 4, 9, 5, 6, 9]);
        // The second candidate (tokens 6..9) sees the message, the question and itself.
        for j in [0, 1, 2, 3, 6, 7] {
            assert!(sees(&e, 7, j), "token 7 should see token {j}");
        }
        // Not its sibling, nor what comes after it.
        for j in [4, 5, 8] {
            assert!(!sees(&e, 7, j), "token 7 should not see token {j}");
        }
        // The message never sees what follows it.
        assert!(!sees(&e, 1, 2));
    }

    #[test]
    fn every_branch_restarts_where_its_question_ends() {
        let e = one_question();
        assert_eq!(e.position_ids, [0, 1, 2, 3, 4, 5, 4, 5, 6]);
    }

    #[test]
    fn readouts_are_the_last_token_of_the_question_and_each_candidate() {
        let e = one_question();
        assert_eq!(e.readouts, [3, 5, 8]);
        assert_eq!(e.groups, [3]);
    }

    #[test]
    fn each_question_restarts_after_the_message_and_sees_only_it() {
        let e = tree(
            vec![1, 2],
            vec![
                (vec![3, 9], vec![vec![4, 9]]),
                (vec![7, 9], vec![vec![8, 9]]),
            ],
            None,
        )
        .unwrap();
        assert_eq!(e.input_ids, [1, 2, 3, 9, 4, 9, 7, 9, 8, 9]);
        assert_eq!(e.position_ids, [0, 1, 2, 3, 4, 5, 2, 3, 4, 5]);
        // The second question sees the message but not the first question's tokens.
        assert!(sees(&e, 6, 1) && !sees(&e, 6, 3) && !sees(&e, 6, 5));
        assert_eq!(e.readouts, [3, 5, 7, 9]);
        assert_eq!(e.groups, [2, 2]);
    }
}
