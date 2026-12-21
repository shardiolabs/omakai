//! The model backend: an OpenAI-compatible streaming client, and switching between the
//! models of three providers (CapyCTL recipes, Omarchy's local models, endpoints).
//!
//! The daemon needs two things: [`OpenAiClient`] and [`manager`]. The modules are public
//! for tools and tests that want the parts (recipes, the CapyCTL driver).

pub mod browse;
mod capy_recipes;
pub mod capyctl;
pub mod client;
pub mod create;
pub mod decision;
pub mod hf;
mod endpoint;
pub mod manager;
pub mod omarchy;
pub mod provider;
pub mod recipe;
pub mod tts;

pub use client::{OpenAiClient, RetryPolicy, nearest_effort};
pub use decision::CapyctlDecisionJudge;
pub use browse::add_recipes;
pub use manager::{built_in_default, manager, manager_with, preferred_recipe, recommended};
pub use recipe::{Dirs, Hardware, Recipe};
pub use tts::TtsClient;
