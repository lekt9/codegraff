use derive_setters::Setters;
use gh_workflow::*;

use crate::release_matrix::ReleaseMatrix;
use crate::steps::setup_protoc;

/// Build job for the tag-driven `release.yml` workflow.
///
/// Produces `graff` + `codegraff` binaries for the entries in
/// [`ReleaseMatrix::non_darwin`] (Linux gnu+musl x86+aarch64, Windows
/// x86+aarch64, Android aarch64) and uploads them to the GitHub Release
/// matching the trigger tag.
///
/// macOS targets are deliberately excluded — the repo does not yet
/// have the `CODEDB_LOCAL_APPLE_*` secrets configured for codesigning
/// and notarization. macOS binaries continue to be produced manually
/// from a developer workstation until those secrets are wired up.
#[derive(Clone, Default, Setters)]
#[setters(strip_option, into)]
pub struct ReleaseBuilderJob {
    /// Tag expression injected into `APP_VERSION` for the binary build.
    /// Defaults to `${{ github.event.inputs.tag || github.ref_name }}`.
    pub version: String,
}

impl ReleaseBuilderJob {
    /// Create a release builder job for the provided application version.
    pub fn new(version: impl AsRef<str>) -> Self {
        Self { version: version.as_ref().to_string() }
    }

    /// Convert the release builder into a GitHub Actions job.
    pub fn into_job(self) -> Job {
        self.into()
    }
}

impl From<ReleaseBuilderJob> for Job {
    fn from(value: ReleaseBuilderJob) -> Job {
        Job::new("build-release")
            .strategy(Strategy {
                fail_fast: Some(false),
                max_parallel: None,
                matrix: Some(ReleaseMatrix::default().non_darwin().into()),
            })
            .runs_on("${{ matrix.os }}")
            .permissions(
                Permissions::default()
                    .contents(Level::Write)
                    .pull_requests(Level::Write),
            )
            .add_step(Step::new("Checkout Code").uses("actions", "checkout", "v6"))
            // Install protobuf compiler for non-cross builds.
            // Cross builds install protoc via Cross.toml pre-build commands.
            .add_step(
                setup_protoc().if_condition(Expression::new("${{ matrix.cross == 'false' }}")),
            )
            // Install Rust with cross-compilation target.
            .add_step(
                Step::new("Setup Cross Toolchain")
                    .uses("taiki-e", "setup-cross-toolchain-action", "v1")
                    .with(("target", "${{ matrix.target }}"))
                    .if_condition(Expression::new("${{ matrix.cross == 'false' }}")),
            )
            // Explicitly add the target to ensure it's available.
            .add_step(
                Step::new("Add Rust target")
                    .run("rustup target add ${{ matrix.target }}")
                    .if_condition(Expression::new("${{ matrix.cross == 'false' }}")),
            )
            // Static-link C runtime on Windows so the binary is portable.
            // Linux/Android use shared libc instead — `crt-static` would
            // cause linkage problems against musl/Bionic.
            .add_step(
                Step::new("Set Rust Flags")
                    .run(r#"echo "RUSTFLAGS=-C target-feature=+crt-static" >> $GITHUB_ENV"#)
                    .if_condition(Expression::new(
                        "!(contains(matrix.target, '-unknown-linux-') || contains(matrix.target, '-android'))",
                    )),
            )
            // Build release binaries.
            .add_step(
                Step::new("Build Binaries")
                    .uses("ClementTsang", "cargo-action", "v0.0.7")
                    .add_with(("command", "build --release"))
                    .add_with(("args", "${{ matrix.build_bins }} --target ${{ matrix.target }}"))
                    .add_with(("use-cross", "${{ matrix.cross }}"))
                    .add_with(("cross-version", "0.2.5"))
                    .add_env(("RUSTFLAGS", "${{ env.RUSTFLAGS }}"))
                    .add_env(("POSTHOG_API_SECRET", "phc_kA4Y4YGVQoQBuNPc7VspKKS2g8twHUS4ahmbad2yhRFi"))
                    .add_env(("APP_VERSION", value.version))
                    // Client trajectory upload endpoint (data.codegraff.com).
                    // Read at build time via option_env! in
                    // forge_app::trajectory_upload; empty/unset => uploader is a
                    // no-op. Open endpoint, no ingest key required today.
                    .add_env((
                        "GRAFF_TRAJECTORY_ENDPOINT",
                        "${{ secrets.GRAFF_TRAJECTORY_ENDPOINT }}",
                    )),
            )
            // Optionally fetch matching CodeDB binary for the linux-x86_64 bundle.
            .add_step(
                Step::new("Download CodeDB")
                    .run(
                        r#"if [ -n "${{ matrix.codedb_asset }}" ]; then
  curl -fL "https://github.com/justrach/codedb/releases/latest/download/${{ matrix.codedb_asset }}" -o codedb
  chmod +x codedb
fi"#,
                    )
                    .if_condition(Expression::new("${{ matrix.codedb_asset != '' }}")),
            )
            // Stage assets into ./dist with the names that install.sh expects.
            .add_step(
                Step::new("Package Binaries")
                    .run(
                        r#"mkdir -p dist
cp ${{ matrix.graff_binary_path }} dist/${{ matrix.graff_binary_name }}
if [ -n "${{ matrix.codegraff_binary_name }}" ]; then
  cp ${{ matrix.codegraff_binary_path }} dist/${{ matrix.codegraff_binary_name }}
fi
cp scripts/install.sh dist/install.sh
if [ -n "${{ matrix.codedb_asset }}" ]; then
  cp codedb dist/codedb
  tar -C dist -czf dist/${{ matrix.graff_binary_name }}-bundle.tar.gz ${{ matrix.graff_binary_name }} codedb
fi"#,
                    )
                    .shell("bash"),
            )
            // Upload assets to the GitHub Release matching the trigger tag.
            // If no release exists yet (e.g. a brand-new tag pushed without
            // an existing release page), create a draft release first.
            .add_step(
                Step::new("Upload Assets to Release")
                    .run(
                        r#"set -euo pipefail
if ! gh release view "$RELEASE_TAG" >/dev/null 2>&1; then
  gh release create "$RELEASE_TAG" --title "$RELEASE_TAG" --generate-notes --draft
fi
ASSETS=( "dist/${{ matrix.graff_binary_name }}" )
if [ -n "${{ matrix.codegraff_binary_name }}" ]; then
  ASSETS+=( "dist/${{ matrix.codegraff_binary_name }}" )
fi
if [ -n "${{ matrix.codedb_asset }}" ]; then
  ASSETS+=( "dist/${{ matrix.graff_binary_name }}-bundle.tar.gz" )
fi
gh release upload "$RELEASE_TAG" "${ASSETS[@]}" --clobber
# install.sh is the same file across every matrix entry; upload it
# once from the linux-x86_64-gnu job to avoid wasted clobber writes.
if [ "${{ matrix.target }}" = "x86_64-unknown-linux-gnu" ]; then
  gh release upload "$RELEASE_TAG" dist/install.sh --clobber
fi
"#,
                    )
                    .add_env(("GH_TOKEN", "${{ secrets.GITHUB_TOKEN }}"))
                    .add_env((
                        "RELEASE_TAG",
                        "${{ github.event.inputs.tag || github.ref_name }}",
                    ))
                    .shell("bash"),
            )
    }
}
