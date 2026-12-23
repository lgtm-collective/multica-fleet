//! Portal integration tests, one test binary for all of them (HOME-39): every binary links the
//! whole dependency tree, so one per file made an incremental `cargo test` mostly linking.

mod common;

mod agents;
mod machines;
mod oidc_flow;
mod onboarding;
mod screenshots;
mod skeleton;
mod skills;
mod sso;
mod terminal;
mod usage;
