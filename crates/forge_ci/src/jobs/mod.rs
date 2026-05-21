//! Jobs for CI workflows
//!
//! The bounty + release-draft job builders that the upstream Forge Code
//! workflow used were removed because codegraff does not run a paid
//! bounty program. The `release_build_job` was reintroduced for the
//! tag-driven `release.yml` workflow to ship Linux + Windows binaries
//! on every `v*` tag push; macOS continues to be produced manually
//! until Apple signing secrets are configured.

mod draft_release_update_job;
mod label_sync_job;
mod lint;
mod release_build_job;

pub use draft_release_update_job::*;
pub use label_sync_job::*;
pub use lint::*;
pub use release_build_job::*;
