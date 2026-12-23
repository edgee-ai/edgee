//! A labeller, loading or loaded: what a session labels its turns with, and what Reflex's daemon
//! serves to every session.
//!
//! The model labels a warm-up message once loaded, so the GPU has compiled its kernels before
//! the first real one. One message is labelled at a time: the machine has one GPU.

use std::sync::{Arc, Mutex, RwLock};

use anyhow::{bail, Result};

use crate::session::Labeller;
use crate::{Ask, Label};

enum State {
    Loading,
    Ready(Arc<dyn Labeller>),
    Failed(String),
}

/// Where a model stands, as the daemon reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Loading,
    Ready,
    Failed(String),
}

/// The labeller, and which load it comes from: one that ends after a newer one began is dropped.
struct Slot {
    load: u64,
    state: State,
}

impl Slot {
    fn new(state: State) -> Self {
        Self { load: 0, state }
    }
}

/// A labeller, loading or loaded: cheap to clone, every clone the same.
#[derive(Clone)]
pub struct Model {
    slot: Arc<RwLock<Slot>>,
    /// One message at a time.
    busy: Arc<Mutex<()>>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            slot: Arc::new(RwLock::new(Slot::new(State::Loading))),
            busy: Arc::new(Mutex::new(())),
        }
    }
}

impl Model {
    /// Loads the labeller on a blocking thread and warms it up; `on_done` hears how it went.
    /// A panic while loading fails the model like an error does, rather than leaving it
    /// loading for ever. It takes the place of the labeller loaded before, if any, at once.
    pub fn load<L, F>(&self, load: F, on_done: impl FnOnce(&Result<String>) + Send + 'static)
    where
        L: Labeller,
        F: FnOnce() -> Result<L> + Send + 'static,
    {
        let slot = self.slot.clone();
        let this = {
            let mut slot = slot.write().unwrap();
            slot.load += 1;
            slot.state = State::Loading;
            slot.load
        };
        let settle = move |state: State| {
            let mut slot = slot.write().unwrap();
            if slot.load == this {
                slot.state = state;
            }
        };
        tokio::task::spawn_blocking(move || {
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load().and_then(|labeller| {
                    labeller.label(&Ask {
                        text: "Warm-up.",
                        ..Ask::default()
                    })?;
                    Ok(labeller)
                })
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Reflex: the model crashed while loading")));
            let outcome = match loaded {
                Ok(labeller) => {
                    let run = labeller.run().to_string();
                    settle(State::Ready(Arc::new(labeller)));
                    Ok(run)
                }
                Err(e) => {
                    settle(State::Failed(format!("{e:#}")));
                    Err(e)
                }
            };
            on_done(&outcome);
        });
    }

    /// A model that will not label: `why` answers every ask.
    pub fn failed(why: &str) -> Self {
        let model = Self::default();
        model.slot.write().unwrap().state = State::Failed(why.to_string());
        model
    }

    /// Has `why` answer every ask from now on, whatever was loaded or loading.
    pub fn fail(&self, why: &str) {
        let mut slot = self.slot.write().unwrap();
        slot.load += 1;
        slot.state = State::Failed(why.to_string());
    }

    /// A model whose labeller is already loaded.
    pub fn ready(labeller: impl Labeller) -> Self {
        let model = Self::default();
        model.slot.write().unwrap().state = State::Ready(Arc::new(labeller));
        model
    }

    pub fn readiness(&self) -> Readiness {
        match &self.slot.read().unwrap().state {
            State::Loading => Readiness::Loading,
            State::Ready(_) => Readiness::Ready,
            State::Failed(e) => Readiness::Failed(e.clone()),
        }
    }

    /// The questions the loaded labeller answers.
    pub fn questions(&self) -> Result<Vec<String>> {
        Ok(self.labeller()?.questions())
    }

    /// Labels `ask`, after any message being labelled. Blocks: call it on a blocking thread.
    pub fn label(&self, ask: &Ask) -> Result<Label> {
        let labeller = self.labeller()?;
        let _one_at_a_time = self
            .busy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        labeller.label(ask)
    }

    fn labeller(&self) -> Result<Arc<dyn Labeller>> {
        match &self.slot.read().unwrap().state {
            State::Ready(l) => Ok(l.clone()),
            State::Loading => bail!("Reflex is loading"),
            State::Failed(e) => bail!("{e}"),
        }
    }
}
