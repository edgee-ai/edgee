//! The Qwen3 backbone without its language-model head: token ids in, the last layer's
//! normalised hidden states out.
//!
//! Unlike a text generator it takes each token's position and the full attention mask
//! from the caller, as the Reflex layout needs (`encode.rs`): branches that restart
//! their positions and do not see each other. Numerics follow Hugging Face's Qwen3, the RMS
//! norms summed in float32. On a Mac's GPU, attention runs in candle's fused kernel (as
//! PyTorch's `sdpa` does): the `T × T` scores are never written out. The CPU, which that
//! kernel does not support, computes them, with the softmax in float32.

use anyhow::{Context, Result};
use candle_core::{DType, Device, Module, Tensor};
use candle_nn::{Embedding, Linear, VarBuilder};
use serde::Deserialize;

/// The fields of Hugging Face's `config.json` the forward pass reads.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub vocab_size: usize,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub num_hidden_layers: usize,
    pub num_attention_heads: usize,
    pub num_key_value_heads: usize,
    pub head_dim: usize,
    pub rms_norm_eps: f64,
    /// Where transformers 4 writes it; transformers 5 nests it in `rope_parameters`.
    rope_theta: Option<f64>,
    rope_parameters: Option<RopeParameters>,
    /// Qwen3 has no attention biases; a model with them would be read wrong.
    #[serde(default)]
    attention_bias: bool,
    #[serde(default)]
    hidden_act: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RopeParameters {
    rope_theta: f64,
    rope_type: Option<String>,
}

impl Config {
    /// Refuses a model this forward pass would compute wrong, or divide by zero on.
    pub fn validate(&self) -> Result<()> {
        let (heads, kv_heads) = (self.num_attention_heads, self.num_key_value_heads);
        if heads == 0 || kv_heads == 0 || heads % kv_heads != 0 || self.head_dim == 0 {
            anyhow::bail!(
                "Reflex: config.json's attention heads ({heads}, {kv_heads} key/value, {} wide) are not a Qwen3 layout",
                self.head_dim
            );
        }
        if self.attention_bias {
            anyhow::bail!("Reflex: attention biases are not supported");
        }
        if let Some(act) = self.hidden_act.as_deref().filter(|&a| a != "silu") {
            anyhow::bail!("Reflex: activation {act} is not supported");
        }
        self.rope_theta()?;
        Ok(())
    }

    /// The rotary base, refusing any scaling this forward pass does not implement.
    pub fn rope_theta(&self) -> Result<f64> {
        match (&self.rope_parameters, self.rope_theta) {
            (Some(p), _) if p.rope_type.as_deref().is_some_and(|t| t != "default") => {
                anyhow::bail!("Reflex: rope type {:?} is not supported", p.rope_type)
            }
            (Some(p), _) => Ok(p.rope_theta),
            (None, Some(theta)) => Ok(theta),
            (None, None) => anyhow::bail!("Reflex: config.json has no rope_theta"),
        }
    }
}

/// An RMS norm computed in float32, scaled in the model dtype.
struct RmsNorm {
    weight: Tensor,
    eps: f64,
}

impl RmsNorm {
    fn new(size: usize, eps: f64, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            weight: vb.get(size, "weight")?,
            eps,
        })
    }

    /// candle's fused kernel: one pass instead of eight, the sum taken in float32.
    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        Ok(candle_nn::ops::rms_norm(x, &self.weight, self.eps as f32)?)
    }
}

struct Attention {
    q_proj: Linear,
    k_proj: Linear,
    v_proj: Linear,
    o_proj: Linear,
    q_norm: RmsNorm,
    k_norm: RmsNorm,
    heads: usize,
    kv_heads: usize,
    head_dim: usize,
}

impl Attention {
    fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        let (h, d) = (cfg.hidden_size, cfg.head_dim);
        Ok(Self {
            q_proj: candle_nn::linear_no_bias(h, cfg.num_attention_heads * d, vb.pp("q_proj"))?,
            k_proj: candle_nn::linear_no_bias(h, cfg.num_key_value_heads * d, vb.pp("k_proj"))?,
            v_proj: candle_nn::linear_no_bias(h, cfg.num_key_value_heads * d, vb.pp("v_proj"))?,
            o_proj: candle_nn::linear_no_bias(cfg.num_attention_heads * d, h, vb.pp("o_proj"))?,
            q_norm: RmsNorm::new(d, cfg.rms_norm_eps, vb.pp("q_norm"))?,
            k_norm: RmsNorm::new(d, cfg.rms_norm_eps, vb.pp("k_norm"))?,
            heads: cfg.num_attention_heads,
            kv_heads: cfg.num_key_value_heads,
            head_dim: d,
        })
    }

    /// `x` is `(T, hidden)`; `cos`/`sin` are `(T, head_dim / 2)`.
    fn forward(&self, x: &Tensor, cos: &Tensor, sin: &Tensor, mask: &Mask) -> Result<Tensor> {
        let t = x.dim(0)?;
        let split = |proj: &Linear, norm: Option<&RmsNorm>, heads: usize| -> Result<Tensor> {
            let y = proj.forward(x)?.reshape((t, heads, self.head_dim))?;
            let y = match norm {
                Some(norm) => norm.forward(&y)?,
                None => y,
            };
            // (1, heads, T, head_dim)
            Ok(y.transpose(0, 1)?.unsqueeze(0)?.contiguous()?)
        };
        let q = split(&self.q_proj, Some(&self.q_norm), self.heads)?;
        let k = split(&self.k_proj, Some(&self.k_norm), self.kv_heads)?;
        let v = split(&self.v_proj, None, self.kv_heads)?;
        let q = candle_nn::rotary_emb::rope(&q, cos, sin)?;
        let k = candle_nn::rotary_emb::rope(&k, cos, sin)?;

        let scale = 1.0 / (self.head_dim as f64).sqrt();
        let out = match mask {
            // The fused kernel reads the key/value heads each query head shares in place.
            Mask::Fused(mask) => {
                candle_nn::ops::sdpa(&q, &k, &v, Some(mask), false, scale as f32, 1.0)?
            }
            Mask::Additive(mask) => {
                let k = repeat_kv(k, self.heads / self.kv_heads)?;
                let v = repeat_kv(v, self.heads / self.kv_heads)?;
                let scores = (q.matmul(&k.transpose(2, 3)?.contiguous()?)? * scale)?;
                let weights = candle_nn::ops::softmax_last_dim(
                    &scores.to_dtype(DType::F32)?.broadcast_add(mask)?,
                )?
                .to_dtype(q.dtype())?;
                weights.matmul(&v)?
            }
        }; // (1, heads, T, head_dim)
        let out = out
            .squeeze(0)?
            .transpose(0, 1)?
            .contiguous()?
            .reshape((t, self.heads * self.head_dim))?;
        Ok(self.o_proj.forward(&out)?)
    }
}

/// The attention mask in the form each path takes: for the fused kernel, `(1, heads, T, T)`
/// in the model dtype (one `T × T` mask broadcast to every head, not copied); for the
/// computed scores, `(T, T)` in float32. Either way 0 where a token may attend, -inf where not.
enum Mask {
    Fused(Tensor),
    Additive(Tensor),
}

/// Each key/value head repeated for the query heads that share it.
fn repeat_kv(x: Tensor, times: usize) -> Result<Tensor> {
    if times == 1 {
        return Ok(x);
    }
    let (b, kv, t, d) = x.dims4()?;
    Ok(x.unsqueeze(2)?
        .expand((b, kv, times, t, d))?
        .contiguous()?
        .reshape((b, kv * times, t, d))?)
}

struct Mlp {
    gate_proj: Linear,
    up_proj: Linear,
    down_proj: Linear,
}

impl Mlp {
    fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        let (h, i) = (cfg.hidden_size, cfg.intermediate_size);
        Ok(Self {
            gate_proj: candle_nn::linear_no_bias(h, i, vb.pp("gate_proj"))?,
            up_proj: candle_nn::linear_no_bias(h, i, vb.pp("up_proj"))?,
            down_proj: candle_nn::linear_no_bias(i, h, vb.pp("down_proj"))?,
        })
    }

    fn forward(&self, x: &Tensor) -> Result<Tensor> {
        let gated = self
            .gate_proj
            .forward(x)?
            .silu()?
            .mul(&self.up_proj.forward(x)?)?;
        Ok(self.down_proj.forward(&gated)?)
    }
}

struct Layer {
    input_layernorm: RmsNorm,
    self_attn: Attention,
    post_attention_layernorm: RmsNorm,
    mlp: Mlp,
}

impl Layer {
    fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            input_layernorm: RmsNorm::new(
                cfg.hidden_size,
                cfg.rms_norm_eps,
                vb.pp("input_layernorm"),
            )?,
            self_attn: Attention::new(cfg, vb.pp("self_attn"))?,
            post_attention_layernorm: RmsNorm::new(
                cfg.hidden_size,
                cfg.rms_norm_eps,
                vb.pp("post_attention_layernorm"),
            )?,
            mlp: Mlp::new(cfg, vb.pp("mlp"))?,
        })
    }

    fn forward(&self, x: &Tensor, cos: &Tensor, sin: &Tensor, mask: &Mask) -> Result<Tensor> {
        let attended = self
            .self_attn
            .forward(&self.input_layernorm.forward(x)?, cos, sin, mask)?;
        let x = (x + attended)?;
        let fed = self
            .mlp
            .forward(&self.post_attention_layernorm.forward(&x)?)?;
        Ok((x + fed)?)
    }
}

/// The backbone, loaded once and run on any layout.
pub struct Backbone {
    embed_tokens: Embedding,
    layers: Vec<Layer>,
    norm: RmsNorm,
    inv_freq: Tensor,
    heads: usize,
    dtype: DType,
    device: Device,
}

impl Backbone {
    pub fn new(cfg: &Config, vb: VarBuilder) -> Result<Self> {
        let embed_tokens =
            candle_nn::embedding(cfg.vocab_size, cfg.hidden_size, vb.pp("embed_tokens"))?;
        let layers = (0..cfg.num_hidden_layers)
            .map(|i| Layer::new(cfg, vb.pp(format!("layers.{i}"))))
            .collect::<Result<Vec<_>>>()
            .context("Reflex: loading the backbone's layers")?;
        let norm = RmsNorm::new(cfg.hidden_size, cfg.rms_norm_eps, vb.pp("norm"))?;
        let half = cfg.head_dim / 2;
        let theta = cfg.rope_theta()?;
        let inv_freq: Vec<f32> = (0..half)
            .map(|i| 1.0 / theta.powf((2 * i) as f64 / cfg.head_dim as f64) as f32)
            .collect();
        let inv_freq = Tensor::from_vec(inv_freq, (1, half), vb.device())?;
        Ok(Self {
            embed_tokens,
            layers,
            norm,
            inv_freq,
            heads: cfg.num_attention_heads,
            dtype: vb.dtype(),
            device: vb.device().clone(),
        })
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// The hidden states `(T, hidden)` of `ids` at `positions`, where token `i` may attend
    /// to token `j` when `allowed[i * T + j]`.
    pub fn forward(&self, ids: &[u32], positions: &[u32], allowed: &[bool]) -> Result<Tensor> {
        let t = ids.len();
        let ids = Tensor::new(ids, &self.device)?;
        let positions: Vec<f32> = positions.iter().map(|&p| p as f32).collect();
        let positions = Tensor::from_vec(positions, (t, 1), &self.device)?;
        // (T, head_dim / 2), in float32 then in the model dtype, as Hugging Face does.
        let freqs = positions.matmul(&self.inv_freq)?;
        let cos = freqs.cos()?.to_dtype(self.dtype)?;
        let sin = freqs.sin()?.to_dtype(self.dtype)?;
        let mask: Vec<f32> = allowed
            .iter()
            .map(|&a| if a { 0.0 } else { f32::NEG_INFINITY })
            .collect();
        let mask = Tensor::from_vec(mask, (t, t), &self.device)?;
        let mask = if self.device.is_metal() {
            Mask::Fused(
                mask.to_dtype(self.dtype)?
                    .reshape((1, 1, t, t))?
                    .broadcast_as((1, self.heads, t, t))?,
            )
        } else {
            Mask::Additive(mask)
        };

        let mut x = self.embed_tokens.forward(&ids)?;
        for layer in &self.layers {
            x = layer.forward(&x, &cos, &sin, &mask)?;
        }
        self.norm.forward(&x)
    }
}
