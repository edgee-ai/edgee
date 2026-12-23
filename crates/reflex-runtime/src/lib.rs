//! Reflex Code's daemon, as both the Edgee CLI and `edgee-reflex-runtime` run it.
//!
//! The CLI serves the model itself on the CPU or the Mac's GPU (`edgee reflex daemon`). For a
//! GPU its own build leaves out, it starts `edgee-reflex-runtime` instead: this crate built with
//! that GPU's backend (the `cuda` feature), installed by `edgee reflex pull`. Both serve the same
//! protocol on the same socket ([`reflex_proxy::daemon`]), so sessions can't tell them apart.

#[cfg(unix)]
pub mod daemon;

use serde::{Deserialize, Serialize};

pub use reflex_model::reference::Evaluation;

/// What `edgee-reflex-runtime check` prints: how the runtime's GPU answered the reference
/// messages, or why it could not run them.
#[derive(Debug, Serialize, Deserialize)]
pub struct CheckReport {
    /// The device as messages call it, e.g. `GPU (CUDA)`; empty when there was none to use.
    pub device: String,
    /// The precision it ran in: `float16`, `bfloat16` or `float32`.
    pub dtype: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<Evaluation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `edgee-reflex-runtime probe` prints: whether this runtime has a GPU it can use.
#[derive(Debug, Serialize, Deserialize)]
pub struct Probe {
    /// The backend this runtime was built with: `cuda`, `metal`, or `none`.
    pub backend: String,
    pub ok: bool,
    #[serde(default)]
    pub device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The name of a precision, as messages and reports give it.
pub fn dtype_name(dtype: reflex_model::DType) -> &'static str {
    match dtype {
        reflex_model::DType::F16 => "float16",
        reflex_model::DType::BF16 => "bfloat16",
        _ => "float32",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_read_back_with_or_without_a_result() {
        let failed = CheckReport {
            device: String::new(),
            dtype: String::new(),
            evaluation: None,
            error: Some("No NVIDIA GPU this runtime can use".into()),
        };
        let json = serde_json::to_string(&failed).unwrap();
        assert!(!json.contains("evaluation"), "{json}");
        let back: CheckReport = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.error.as_deref(),
            Some("No NVIDIA GPU this runtime can use")
        );
        let probe: Probe =
            serde_json::from_str(r#"{"backend":"cuda","ok":true,"device":"GPU (CUDA)"}"#).unwrap();
        assert!(probe.ok && probe.error.is_none());
    }

    #[test]
    fn precisions_are_named_as_messages_give_them() {
        assert_eq!(dtype_name(reflex_model::DType::F16), "float16");
        assert_eq!(dtype_name(reflex_model::DType::BF16), "bfloat16");
        assert_eq!(dtype_name(reflex_model::DType::F32), "float32");
    }
}
