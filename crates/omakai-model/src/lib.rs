//! The model backend: an OpenAI-compatible streaming client, and switching between the
//! models of three providers (Keystone recipes, Omarchy's local models, endpoints).
//!
//! The daemon needs two things: [`OpenAiClient`] and [`manager`]. The modules are public
//! for tools and tests that want the parts (recipes, the Keystone driver).

pub mod auto_models;
pub mod browse;
mod keystone_recipes;
pub mod keystone;
pub mod client;
pub mod create;
pub mod decision;
pub mod hf;
mod endpoint;
pub mod endpoint_connect;
pub mod manager;
pub mod omarchy;
pub mod provider;
pub mod recipe;
pub mod tts;

pub use client::{
    DEFAULT_FAILURE_THRESHOLD, DEFAULT_FALLBACK_COOLDOWN, FallbackClient, FallbackLeg, OpenAiClient, RetryPolicy,
    nearest_effort,
};
pub use decision::KeystoneDecisionJudge;
pub use browse::add_recipes;
pub use manager::{built_in_default, manager, manager_with, preferred_recipe, recommended};
pub use omakai_core::is_auto_model;
pub use recipe::{Dirs, Hardware, Recipe};
pub use tts::TtsClient;
