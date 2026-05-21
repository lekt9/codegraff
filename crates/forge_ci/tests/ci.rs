use forge_ci::workflows as workflow;

#[test]
fn generate() {
    workflow::generate_ci_workflow();
}

#[test]
fn test_release_drafter() {
    workflow::generate_release_drafter_workflow();
}

#[test]
fn test_release_workflow() {
    workflow::generate_release_workflow();
}

// release_publish workflow (the npm/homebrew matrix from upstream
// antinomyhq/*) is still disabled — those targeted repos this fork
// doesn't own. The tag-driven binary release workflow above replaces
// the GitHub Releases asset path.

#[test]
fn test_labels_workflow() {
    workflow::generate_labels_workflow();
}

#[test]
fn test_stale_workflow() {
    workflow::generate_stale_workflow();
}

// autofix workflow disabled — the autofix.ci GitHub App is not installed for
// this repository, so the action errors with "autofix.ci app is not installed
// for this repository." on every PR. Re-enable by restoring this test and the
// `.github/workflows/autofix.yml` file once the app is installed.
//
// #[test]
// fn test_autofix_workflow() {
//     workflow::generate_autofix_workflow();
// }

// bounty workflow disabled — codegraff does not run a paid bounty program,
// so the entire generator + .github/scripts/bounty/ pipeline + bounty.yml
// were removed. The upstream Forge Code project still uses this; if we ever
// want it back, restore from `tailcallhq/forgecode`.
