//! Git inspection with a private configuration and a bounded metadata snapshot.

use std::path::{Path, PathBuf};

use grapt_permission::session_mode::GitInspection;
use grapt_worktree::InspectionLayout;

use super::{git, GitInspectionError, GitScope, DIFF_DEADLINE, MAX_DIFF_BYTES};

pub(in crate::dogfood) async fn inspect_git(
    root: &Path,
    inspection: GitInspection,
) -> Result<Vec<u8>, GitInspectionError> {
    tokio::time::timeout(DIFF_DEADLINE, async {
        PreparedInspection::new(root).await?.read(inspection).await
    })
    .await?
}

pub(super) struct PreparedInspection {
    root: PathBuf,
    binary: PathBuf,
    objects: PathBuf,
    scratch: Scratch,
}

impl PreparedInspection {
    pub(super) async fn new(root: &Path) -> Result<Self, GitInspectionError> {
        let (binary, layout) = lookup(root).await?;
        let head = metadata(root, &binary, &layout).await?;
        let (scratch, objects) = tokio::task::spawn_blocking(move || {
            let objects = layout.object_directory()?;
            Ok::<_, GitInspectionError>((Scratch::new(head.snapshot(&layout)?), objects))
        })
        .await??;
        Ok(Self {
            root: root.to_owned(),
            binary,
            objects,
            scratch,
        })
    }

    pub(super) async fn read(
        &self,
        inspection: GitInspection,
    ) -> Result<Vec<u8>, GitInspectionError> {
        let (_, output) = git(
            &self.root,
            arguments(inspection),
            &[],
            MAX_DIFF_BYTES,
            false,
            GitScope::Isolated {
                binary: &self.binary,
                scratch: &self.scratch.path,
                objects: &self.objects,
            },
        )
        .await?;
        Ok(output)
    }
}

/// Keep temporary files alive through cancellation and run their cleanup off
/// the async worker, including when the provider cancels the inspection.
struct Scratch {
    path: PathBuf,
    directory: Option<tempfile::TempDir>,
}

impl Scratch {
    fn new(directory: tempfile::TempDir) -> Self {
        Self {
            path: directory.path().to_owned(),
            directory: Some(directory),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            tokio::task::spawn_blocking(move || drop(directory));
        }
    }
}

fn arguments(inspection: GitInspection) -> &'static [&'static str] {
    match inspection {
        GitInspection::Status => &["status", "--ignore-submodules=all"],
        GitInspection::ShortStatus => &["status", "--short", "--ignore-submodules=all"],
        GitInspection::Diff => &[
            "diff",
            "--no-textconv",
            "--no-ext-diff",
            "--no-color",
            "--ignore-submodules=all",
            "--",
        ],
        GitInspection::Log => &["log", "--max-count=20", "--no-patch", "--no-show-signature"],
    }
}

async fn lookup(root: &Path) -> Result<(PathBuf, InspectionLayout), GitInspectionError> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        use crate::dogfood::shell_environment::{configured_program, EnvironmentError};
        let name = if cfg!(windows) { "git.exe" } else { "git" };
        let path =
            std::env::var_os("PATH").ok_or_else(|| EnvironmentError::MissingPath("Git".into()))?;
        let binary = configured_program::resolve_installed(Path::new(name), &root, &path, "Git")?;
        let layout = grapt_worktree::inspection_layout(&root)?;
        Ok((binary, layout))
    })
    .await?
}

struct Head {
    configuration: &'static str,
    oid: Option<String>,
    reference: Option<String>,
}

async fn metadata(
    root: &Path,
    binary: &Path,
    layout: &InspectionLayout,
) -> Result<Head, GitInspectionError> {
    // These plumbing commands read HEAD and repository format. They do not
    // load file contents or run filters, config includes can only supply data.
    let scope = GitScope::Metadata { binary, layout };
    let (head_status, coordinates) = git(
        root,
        &[
            "rev-parse",
            "--show-object-format",
            "--verify",
            "--quiet",
            "HEAD^{commit}",
        ],
        &[],
        4096,
        true,
        scope,
    )
    .await?;
    let (reference_status, reference) = git(
        root,
        &["symbolic-ref", "--quiet", "HEAD"],
        &[],
        4096,
        true,
        scope,
    )
    .await?;
    let reference = if reference_status == 0 {
        let reference = std::str::from_utf8(&reference)
            .map_err(|_| GitInspectionError::Head)?
            .trim_end_matches(['\r', '\n']);
        if !reference.starts_with("refs/heads/")
            || reference
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'\\')
        {
            return Err(GitInspectionError::Head);
        }
        Some(reference.to_owned())
    } else {
        None
    };
    let coordinates = std::str::from_utf8(&coordinates).map_err(|_| GitInspectionError::Head)?;
    let mut lines = coordinates.lines();
    let (configuration, length) = match lines.next() {
        Some("sha1") => ("[core]\n\trepositoryformatversion = 0\n", 40),
        Some("sha256") => (
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n",
            64,
        ),
        _ => return Err(GitInspectionError::ObjectFormat),
    };
    let oid = lines.next();
    if oid.is_some_and(|oid| oid.len() != length || !oid.bytes().all(|b| b.is_ascii_hexdigit()))
        || oid.is_some() != (head_status == 0)
        || (oid.is_none() && reference.is_none())
        || lines.next().is_some()
    {
        return Err(GitInspectionError::Head);
    }
    Ok(Head {
        configuration,
        oid: oid.map(str::to_owned),
        reference,
    })
}

impl Head {
    fn snapshot(self, layout: &InspectionLayout) -> Result<tempfile::TempDir, GitInspectionError> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path();
        std::fs::create_dir_all(root.join("refs").join("heads"))?;
        std::fs::create_dir(root.join("objects"))?;
        std::fs::write(root.join("config"), self.configuration)?;
        // The ref remains data in packed-refs. It is never used as an OS path.
        let head = match (self.reference, self.oid) {
            (Some(reference), oid) => {
                if let Some(oid) = oid {
                    std::fs::write(root.join("packed-refs"), format!("{oid} {reference}\n"))?;
                }
                format!("ref: {reference}\n")
            }
            (None, Some(oid)) => format!("{oid}\n"),
            (None, None) => return Err(GitInspectionError::Head),
        };
        std::fs::write(root.join("HEAD"), head)?;
        std::fs::create_dir(root.join("info"))?;
        for (path, bytes) in layout.read_inspection_data()? {
            std::fs::write(root.join(path), bytes)?;
        }
        Ok(scratch)
    }
}
