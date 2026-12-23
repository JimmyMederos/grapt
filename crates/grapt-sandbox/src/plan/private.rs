//! The paths the sandbox hides from commands, as one matcher for every other
//! surface. In-process file tools run outside the sandbox, so they ask this
//! type instead of keeping a second list that could drift from the first.

use std::path::{Path, PathBuf};

use super::config::{credential_stores, profile_paths};
use super::{resolve_path, SandboxConfigError};

/// What a private path holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Private {
    /// Grapt's own service state: its database and provider credentials.
    Profile,
    /// A host credential store below the home directory, such as `~/.ssh`.
    CredentialStore,
}

/// The sandbox's hidden paths, held as comparison keys so one path matches
/// under every case and prefix spelling its platform accepts.
#[derive(Debug, Clone)]
pub struct PrivatePaths(Vec<(PathBuf, Private)>);

impl PrivatePaths {
    /// Both the literal slot and the link target of every hidden path. A slot
    /// that cannot be resolved is an error, never an unprotected path.
    pub fn resolve(service_root: &Path, home_dir: &Path) -> Result<Self, SandboxConfigError> {
        let profile = profile_paths(service_root)?
            .into_iter()
            .map(|path| (key(&path), Private::Profile));
        let stores = credential_stores(home_dir)?
            .into_iter()
            .map(|path| (key(&path), Private::CredentialStore));
        Ok(Self(profile.chain(stores).collect()))
    }

    /// What `path`, already resolved, belongs to; `None` for ordinary files.
    pub fn classify(&self, path: &Path) -> Option<Private> {
        let path = key(path);
        self.0
            .iter()
            .find(|(root, _)| path.starts_with(root))
            .map(|(_, private)| *private)
    }

    /// [`Self::classify`] for a path as requested: links resolve first, and
    /// an absent tail is judged below its nearest existing ancestor.
    pub fn classify_requested(&self, path: &Path) -> Option<Private> {
        resolve_path(path)
            .ok()
            .and_then(|resolved| self.classify(Path::new(&resolved)))
            .or_else(|| self.classify(path))
    }

    /// The private paths still ahead of a walk that starts at `scope`. One
    /// that already holds `scope` was decided when the scope was.
    pub fn beyond(mut self, scope: &Path) -> Self {
        let scope = key(scope);
        self.0.retain(|(root, _)| !scope.starts_with(root));
        self
    }

    /// The private paths for a Session in `workspace`. A user who opens a
    /// workspace inside the profile chose to work on those files; credential
    /// stores stay private wherever the workspace is.
    pub fn for_workspace(mut self, workspace: &Path) -> Self {
        let workspace = key(workspace);
        self.0
            .retain(|(root, kind)| *kind != Private::Profile || !workspace.starts_with(root));
        self
    }
}

/// Resolved roots are UTF-8, so a lossy tail cannot hide a path below one.
fn key(path: &Path) -> PathBuf {
    PathBuf::from(grapt_types::path::comparison_key(&path.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_matches_by_component_through_links_and_absent_tails(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let (home, service) = (base.join("home"), base.join("service"));
        std::fs::create_dir_all(home.join(".aws"))?;
        let private = PrivatePaths::resolve(&service, &home)?;
        let store = Some(Private::CredentialStore);
        assert_eq!(private.classify(&home.join(".aws/credentials")), store);
        assert_eq!(private.classify(&home.join(".npmrc")), store);
        assert_eq!(private.classify(&home.join(".aws-notes")), None);
        assert_eq!(
            private.classify(&service.join("db")),
            Some(Private::Profile)
        );
        let ahead = private.clone().beyond(&home.join(".aws/sso"));
        assert_eq!(ahead.classify(&home.join(".aws/credentials")), None);
        assert_eq!(ahead.classify(&home.join(".ssh")), store);
        let opened = private.clone().for_workspace(&service.join("work"));
        assert_eq!(opened.classify(&service.join("db")), None);
        let opened = private.clone().for_workspace(&home.join(".ssh/work"));
        assert_eq!(opened.classify(&home.join(".ssh/id_rsa")), store);
        #[cfg(unix)]
        {
            let elsewhere = base.join("keys");
            std::fs::create_dir(&elsewhere)?;
            std::os::unix::fs::symlink(&elsewhere, home.join(".ssh"))?;
            std::os::unix::fs::symlink(home.join(".aws"), base.join("link"))?;
            let private = PrivatePaths::resolve(&service, &home)?;
            assert_eq!(private.classify(&elsewhere.join("id_rsa")), store);
            let absent = base.join("link/absent/file");
            assert_eq!(private.classify_requested(&absent), store);
        }
        #[cfg(windows)]
        {
            let shouted = home.to_string_lossy().to_uppercase().replace("\\\\?\\", "");
            let shouted = Path::new(&shouted).join(".AWS\\CREDENTIALS");
            assert_eq!(private.classify(&shouted), store);
        }
        Ok(())
    }
}
