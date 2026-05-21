use std::collections::HashMap;

use gh_workflow::generate::Generate;
use gh_workflow::*;

use crate::jobs::ReleaseBuilderJob;

/// Generate the tag-driven release workflow (`.github/workflows/release.yml`).
///
/// Triggered by:
/// - `push.tags: [v*]` — every annotated tag whose name starts with `v`
///   produces a fresh build and uploads the resulting binaries to the
///   GitHub Release matching the tag (creating a draft release first
///   if none exists).
/// - `workflow_dispatch.inputs.tag` — manual run for an existing tag,
///   useful for re-cutting a release after a hotfix lands on the
///   release branch and the tag is force-moved.
///
/// macOS targets are intentionally excluded; see
/// [`crate::jobs::ReleaseBuilderJob`] for rationale. macOS binaries
/// continue to be produced manually until `CODEDB_LOCAL_APPLE_*`
/// secrets are wired into the repo.
pub fn generate_release_workflow() {
    // The `Setters`-derived `.default(...)` method shadows
    // `Default::default()`, so build the struct with field literals to
    // sidestep the static-vs-method-call ambiguity.
    let mut inputs: HashMap<String, WorkflowDispatchInput> = HashMap::new();
    inputs.insert(
        "tag".to_string(),
        WorkflowDispatchInput {
            description: "Tag to build/upload (e.g. v0.1.9)".to_string(),
            required: true,
            input_type: "string".to_string(),
            default: Some("v0.1.9".to_string()),
        },
    );

    let events = Event::default()
        .push(Push::default().add_tag("v*"))
        .workflow_dispatch(WorkflowDispatch { inputs });

    let build_release_job =
        ReleaseBuilderJob::new("${{ github.event.inputs.tag || github.ref_name }}").into_job();

    let workflow = Workflow::default()
        .name("release")
        .on(events)
        .concurrency(
            Concurrency::default()
                .group("${{ github.workflow }}-${{ github.event.inputs.tag || github.ref_name }}")
                .cancel_in_progress(false),
        )
        .add_job("build_release", build_release_job);

    Generate::new(workflow).name("release.yml").generate().unwrap();
}
