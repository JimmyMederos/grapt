//! The paths the sandbox hides from commands, as one matcher for every other
//! surface. In-process file tools run outside the sandbox, so they ask this
//! type instead of keeping a second list that could drift from the first.

use std::path::{Component, Path, PathBuf};

use super::config::{credential_slots, profile_paths};
use super::{resolve_path, PathResolveError, SandboxConfigError};

/// Links followed by hand before a path is refused: past the 40 Linux and the
/// 63 Windows allow, so no path the system would open is refused.
const LINKS: usize = 64;

/// What a private path holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Private {
    /// Grapt's own service state: its database and provider credentials.
    Profile,
    /// A host credential store below the home directory, such as `~/.ssh`.
    CredentialStore,
}

/// The sandbox's hidden paths. Each is held by spelling and by the filesystem
/// objects it is made of, so a share, mount or link that names one some other
/// way is still that path.
#[derive(Debug, Clone)]
pub struct PrivatePaths {
    hidden: Vec<(Place, Private)>,
    /// The Session's workspace, which stays open inside the profile.
    workspace: Option<Place>,
}

impl PrivatePaths {
    /// Both the literal slot and the link target of every hidden path. A store
    /// that cannot be examined keeps its slot; an unresolvable home or service
    /// root is an error, never an unprotected path.
    pub fn resolve(service_root: &Path, home_dir: &Path) -> Result<Self, SandboxConfigError> {
        let home = PathBuf::from(resolve_path(home_dir).map_err(SandboxConfigError::Resolve)?);
        let mut hidden = Vec::new();
        for path in profile_paths(service_root)? {
            hidden.push((Place::of(&path), Private::Profile));
        }
        for store in credential_slots(&home) {
            let slot = match (store.parent(), store.file_name()) {
                (Some(parent), Some(name)) => landing(parent)
                    .unwrap_or_else(|_| parent.to_path_buf())
                    .join(name),
                _ => store,
            };
            // A slot that loops leads nowhere else, and is held below.
            if let Ok(target) = landing(&slot) {
                hidden.push((Place::of(&target), Private::CredentialStore));
            }
            hidden.push((Place::of(&slot), Private::CredentialStore));
        }
        Ok(Self {
            hidden,
            workspace: None,
        })
    }

    /// What `path` belongs to; `None` for ordinary files.
    pub fn classify(&self, path: &Path) -> Option<Private> {
        let place = Place::of(path);
        let nearest = |kind| {
            self.hidden
                .iter()
                .filter(|(_, private)| *private == kind)
                .filter_map(|(root, _)| place.below(root))
                .min()
        };
        // A `..` can climb back out, so it never earns the workspace's exemption.
        let climbs = place
            .key
            .components()
            .any(|part| part == Component::ParentDir);
        let workspace = self.workspace.as_ref().filter(|_| !climbs);
        let opened = workspace.and_then(|root| place.below(root));
        match nearest(Private::Profile) {
            // The nearer root owns the file, and a workspace that is the
            // profile itself was opened on purpose.
            Some(depth) if opened.is_none_or(|opened| opened > depth) => Some(Private::Profile),
            _ => nearest(Private::CredentialStore).map(|_| Private::CredentialStore),
        }
    }

    /// [`Self::classify`] for a path as requested: where it leads, and also
    /// where it is, since a link inside a store is part of the store. A path
    /// whose links never end is an error, never an ordinary file.
    pub fn classify_requested(&self, path: &Path) -> Result<Option<Private>, PathResolveError> {
        Ok(
            match (self.classify(&landing(path)?), self.classify(path)) {
                (Some(Private::Profile), _) | (_, Some(Private::Profile)) => Some(Private::Profile),
                (led, named) => led.or(named),
            },
        )
    }

    /// The private paths still ahead of a walk that starts at `scope`. One
    /// that already holds `scope` was decided when the scope was.
    pub fn beyond(mut self, scope: &Path) -> Self {
        let scope = Place::of(scope);
        self.hidden.retain(|(root, _)| scope.below(root).is_none());
        self
    }

    /// Whether a walk must step around `entry`. Its directory was already
    /// judged, so only the entry itself is examined.
    pub fn withholds(&self, entry: &Path) -> bool {
        let (key, object) = (key(entry), Object::at(entry));
        self.hidden.iter().any(|(root, _)| {
            key.starts_with(&root.key) || (object.is_some() && root.object() == object)
        })
    }

    /// The private paths for a Session in `workspace`. A user who opens a
    /// workspace inside the profile, and a child placed there, works on those
    /// files only: the rest of the profile, and every credential store, stays
    /// private.
    pub fn for_workspace(mut self, workspace: &Path) -> Self {
        self.workspace = Some(Place::of(workspace));
        self
    }
}

/// A path's comparison spelling, and each existing ancestor with the
/// remainder below it, the path itself first.
#[derive(Debug, Clone)]
struct Place {
    key: PathBuf,
    objects: Vec<(Object, PathBuf)>,
}

impl Place {
    fn of(path: &Path) -> Self {
        let objects = path.ancestors().filter_map(|ancestor| {
            let rest = path.strip_prefix(ancestor).ok()?;
            Some((Object::at(ancestor)?, key(rest)))
        });
        Self {
            key: key(path),
            objects: objects.collect(),
        }
    }

    /// The object the whole path names, when it exists.
    fn object(&self) -> Option<Object> {
        let (object, rest) = self.objects.first()?;
        rest.as_os_str().is_empty().then_some(*object)
    }

    /// How many components below `root` this lies; `None` outside it.
    fn below(&self, root: &Self) -> Option<usize> {
        let shared = self.objects.iter().flat_map(|(object, rest)| {
            root.objects
                .iter()
                .filter(move |(held, _)| held == object)
                .map(move |(_, tail)| (rest, tail))
        });
        std::iter::once((&self.key, &root.key))
            .chain(shared)
            .filter_map(|(path, root)| path.strip_prefix(root).ok())
            .map(|rest| rest.components().count())
            .min()
    }
}

/// A file or directory's identity on this host, whatever path reached it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Object(u64, u64);

impl Object {
    #[cfg(unix)]
    fn at(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self(metadata.dev(), metadata.ino()))
    }

    /// Asks for no access, so an unreadable file still has an identity, and
    /// closes at once: a held handle can block moving an ancestor.
    #[cfg(windows)]
    fn at(path: &Path) -> Option<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        let found = winapi_util::file::information(&file).ok()?;
        // A filesystem without file indexes reports zero for every file.
        (found.file_index() != 0).then(|| Self(found.volume_serial_number(), found.file_index()))
    }

    #[cfg(not(any(unix, windows)))]
    fn at(_path: &Path) -> Option<Self> {
        None
    }
}

/// Where `path` leads, even through a link whose target is absent or past a
/// directory this account cannot search. What does not exist stays as spelled.
fn landing(path: &Path) -> Result<PathBuf, PathResolveError> {
    std::fs::canonicalize(path).or_else(|_| follow(path, |link| std::fs::read_link(link).ok()))
}

/// Resolve `path` a component at a time, as the system does: `..` leaves the
/// directory a link led to. A link's target is queued ahead of what remains,
/// never joined to it: joining to a verbatim Windows path rewrites `..`.
fn follow(
    path: &Path,
    read_link: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<PathBuf, PathResolveError> {
    let (mut resolved, mut ahead) = (PathBuf::new(), vec![path.to_path_buf()]);
    let mut links = 0;
    while let Some(segment) = ahead.pop() {
        let mut parts = segment.components();
        let Some(part) = parts.next() else {
            continue;
        };
        ahead.push(parts.as_path().to_path_buf());
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                let next = resolved.join(part);
                match read_link(&next) {
                    Some(_) if links == LINKS => return Err(PathResolveError::TooManyLinks),
                    Some(target) => {
                        links += 1;
                        ahead.push(target);
                    }
                    None => resolved = next,
                }
            }
        }
    }
    Ok(resolved)
}

/// Resolved roots are UTF-8, so a lossy tail cannot hide a path below one.
fn key(path: &Path) -> PathBuf {
    let key = grapt_types::path::comparison_key(&path.to_string_lossy());
    let local = cfg!(windows).then(|| local_drive(&key)).flatten();
    PathBuf::from(local.unwrap_or(key))
}

/// The drive path behind this host's own administrative share, as in
/// `//localhost/c$/users`. Identity finds the other share spellings, but only
/// where the share can be opened.
fn local_drive(key: &str) -> Option<String> {
    let mut parts = key.strip_prefix("//")?.splitn(3, '/');
    let (host, share) = (parts.next()?, parts.next()?);
    let loopback = matches!(host, "localhost" | "--1.ipv6-literal.net")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback());
    let drive = share.strip_suffix('$')?;
    let drive = drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic();
    (loopback && drive).then(|| format!("{}:/{}", &share[..1], parts.next().unwrap_or_default()))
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
        let work = service.join("worktrees/child");
        std::fs::create_dir_all(&work)?;
        let opened = private.clone().for_workspace(&work);
        assert_eq!(opened.classify(&work.join("src/lib.rs")), None);
        let profile = Some(Private::Profile);
        for outside in ["basic.credential", "worktrees/other/file", "worktrees"] {
            assert_eq!(opened.classify(&service.join(outside)), profile);
        }
        let opened = private.clone().for_workspace(&home.join(".ssh/work"));
        assert_eq!(opened.classify(&home.join(".ssh/id_rsa")), store);
        #[cfg(windows)]
        {
            let shouted = home.to_string_lossy().to_uppercase().replace("\\\\?\\", "");
            assert_eq!(
                private.classify(&Path::new(&shouted).join(".AWS\\CREDENTIALS")),
                store
            );
            // By spelling, and by identity wherever the share can be opened.
            for host in ["localhost", "127.0.0.1", "LOCALHOST"] {
                let share = format!("\\\\{host}\\{}", shouted.replacen(':', "$", 1));
                let share = Path::new(&share);
                assert_eq!(private.classify(&share.join(".aws\\credentials")), store);
                assert!(private.withholds(&share.join(".aws")));
            }
            // Only identity knows this host by its own name.
            let host = std::env::var("COMPUTERNAME")?;
            let share = format!("\\\\{host}\\{}", shouted.replacen(':', "$", 1));
            let store_there = Path::new(&share).join(".aws");
            if store_there.exists() {
                assert_eq!(private.classify(&store_there.join("absent")), store);
                assert!(private.withholds(&store_there));
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_aliases_and_unreadable_stores_stay_private() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let (home, service, keys) = (base.join("home"), base.join("service"), base.join("keys"));
        let work = service.join("work");
        for directory in [&home.join(".aws"), &home.join(".docker"), &keys, &work] {
            std::fs::create_dir_all(directory)?;
        }
        std::fs::write(home.join(".npmrc"), "token")?;
        std::fs::write(home.join(".cargo"), "a file where a directory belongs")?;
        symlink(&keys, home.join(".ssh"))?;
        symlink(&base, home.join(".aws/vault"))?;
        symlink(home.join(".aws"), work.join("link"))?;
        symlink(home.join(".kube/absent"), work.join("dangling"))?;
        symlink("../basic.credential", work.join("escape"))?;
        symlink(&service, work.join("up"))?;
        std::fs::hard_link(home.join(".npmrc"), work.join("copy"))?;
        let unreadable = home.join(".docker");
        std::fs::set_permissions(&unreadable, PermissionsExt::from_mode(0o000))?;
        let private = PrivatePaths::resolve(&service, &home);
        let private = private.map(|private| private.for_workspace(&work));
        let judged = private.as_ref().map(|private| {
            [
                keys.join("id_rsa"),
                work.join("link/absent/file"),
                work.join("dangling"),
                work.join("copy"),
                home.join(".aws/vault/ordinary"),
                home.join(".docker/config.json"),
                home.join(".cargo/credentials"),
            ]
            .map(|path| (private.classify_requested(&path).ok().flatten(), path))
        });
        std::fs::set_permissions(&unreadable, PermissionsExt::from_mode(0o700))?;
        for (judged, path) in judged.map_err(|error| error.to_string())? {
            assert_eq!(judged, Some(Private::CredentialStore), "{path:?}");
        }
        let private = private?;
        assert_eq!(private.classify_requested(&work.join("plain"))?, None);
        // Two links that only name each other, one of them in a store.
        symlink(home.join(".aws/loop"), work.join("loop"))?;
        symlink(work.join("loop"), home.join(".aws/loop"))?;
        assert!(private.classify_requested(&work.join("loop")).is_err());
        // The nearer of the workspace and the profile owns a file.
        let above = private.classify(&work.join("up/basic.credential"));
        assert_eq!(above, Some(Private::Profile));
        let whole = private.clone().for_workspace(&service);
        assert_eq!(whole.classify(&service.join("db")), None);
        // Another spelling of a directory is judged by what it is.
        assert!(private.classify(&work.join("link/credentials")).is_some());
        assert!(private.withholds(&work.join("copy")) && private.withholds(&work.join("link")));
        assert_eq!(
            private.classify_requested(&work.join("escape"))?,
            Some(Private::Profile)
        );
        Ok(())
    }

    /// The base is verbatim on Windows, where a joined `..` would be a name.
    #[test]
    fn a_link_climbs_from_where_it_is_and_never_into_the_workspace_exemption(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let work = base.join("service/worktrees/child");
        std::fs::create_dir_all(&work)?;
        let links = |link: &Path| {
            [
                (work.join("up"), PathBuf::from("../../absent.credential")),
                (work.join("deep"), base.join("home/one/two")),
                (work.join("past"), PathBuf::from("deep/../.ssh/absent")),
                (work.join("hop"), work.join("deep")),
                (work.join("via"), PathBuf::from("hop/../key")),
            ]
            .into_iter()
            .find_map(|(at, target)| (at == link).then_some(target))
        };
        let up = follow(&work.join("up"), links)?;
        assert_eq!(up, base.join("service/absent.credential"));
        let past = follow(&work.join("past/key"), links)?;
        assert_eq!(past, base.join("home/one/.ssh/absent/key"));
        // `..` leaves where a chain of absolute links ends, not where it began.
        let via = follow(&work.join("via"), links)?;
        assert_eq!(via, base.join("home/one/key"));
        let endless = |_: &Path| Some(PathBuf::from("again"));
        assert!(follow(&work, endless).is_err());
        let private = PrivatePaths::resolve(&base.join("service"), &base.join("home"))?;
        let private = private.for_workspace(&work);
        let climbs = ["missing", "..", "..", "basic.credential"];
        let climbs = climbs.iter().fold(work, |path, part| {
            PathBuf::from(format!(
                "{}{}{part}",
                path.display(),
                std::path::MAIN_SEPARATOR
            ))
        });
        assert_eq!(private.classify(&climbs), Some(Private::Profile));
        Ok(())
    }

    #[test]
    fn a_loopback_administrative_share_is_its_drive() {
        let local = |path| local_drive(&grapt_types::path::windows_comparison_key(path));
        let key = Some(["c:", "home", ".ssh"].join("/"));
        assert_eq!(local(r"\\?\UNC\LocalHost\C$\Home\.ssh"), key);
        assert_eq!(local(r"\\127.0.0.1\c$\Home\.ssh"), key);
        for other in [
            r"\\server\C$\Home",
            r"\\localhost\share\x",
            r"\\localhost\CC$\x",
        ] {
            assert_eq!(local(other), None);
        }
    }
}
