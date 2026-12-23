//! The role selection every Terraphim process on a host shares.
//!
//! The CLI, the server and the MCP server share one role selection. From
//! 3.0.0 (ADR-3756 revision 2, terraphim-ai#3756 comment 134090) it is one
//! record per field in a plain-file store at `<data dir>/selection`:
//!
//! - `role`: the host's selected role;
//! - `project/<sha256 of the project directory>`: a project's choice. A role
//!   name selects that role; an empty record means the project explicitly
//!   follows the host (the user switched back); no record means the project
//!   has made no choice, so the caller applies its own default (for the
//!   agent, the project configuration's `selected_role`).
//!
//! Each field is replaced atomically on its own, so two processes changing
//! different fields never overwrite each other: there is no read-modify-write
//! of a shared file, and no lock. On one field the last write wins, which is
//! what "the role I chose last" means. The selection takes precedence over
//! the `selected_role` of a persisted Config, which is only the default when
//! no role has been selected.
//!
//! Before 3.0.0 development this was one `selection.json` rewritten whole,
//! which could lose a concurrent change to another field.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use terraphim_store::store_core::selection as fields;
use terraphim_store::{Durability, FileStore, Store};

pub use fields::{MAX_ROLE_LEN, PROJECT_PREFIX, ROLE_KEY, valid_project_hash, valid_role};

/// The directory name, under the data directory.
pub const DIR_NAME: &str = "selection";

/// What is shared: the selected role, and per-project choices keyed by the
/// sha256 (hex) of the project directory, as `terraphim_agent`'s project
/// selections are. A `None` project entry follows the host selection
/// explicitly; a project with no choice is not in the map.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_role: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, Option<String>>,
}

/// `<data_dir>/selection`.
pub fn dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR_NAME)
}

fn io_error(e: terraphim_store::Error) -> io::Error {
    use terraphim_store::ErrorKind as K;
    let kind = match e.kind() {
        K::Corrupt | K::Incompatible => io::ErrorKind::InvalidData,
        K::InvalidKey | K::InvalidValue => io::ErrorKind::InvalidInput,
        K::Unavailable | K::Io => io::ErrorKind::Other,
    };
    io::Error::new(kind, e)
}

fn project_key(hash: &str) -> io::Result<String> {
    fields::project_key(hash).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("project hash {hash:?} is not 64 lower-case hex characters"),
        )
    })
}

/// The selection store at a directory. Reads touch the disk only to read;
/// the first write creates the directory.
#[derive(Debug)]
pub struct SelectionFile {
    store: FileStore,
}

impl SelectionFile {
    /// The selection stored at `dir` (see [`dir_in`]).
    pub fn new(dir: PathBuf) -> Self {
        Self {
            store: FileStore::new(dir),
        }
    }

    /// The selection directory.
    pub fn path(&self) -> &Path {
        self.store.root()
    }

    fn read_role(&self, key: &str) -> io::Result<Option<String>> {
        match self.store.get(key).map_err(io_error)? {
            None => Ok(None),
            Some(value) => String::from_utf8(value.payload)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        }
    }

    fn put_role(&self, key: &str, role: &str) -> io::Result<()> {
        if !valid_role(role) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{role:?} is not a valid role name"),
            ));
        }
        self.store
            .put(key, role.as_bytes(), Durability::Durable)
            .map_err(io_error)
    }

    fn remove(&self, key: &str) -> io::Result<()> {
        self.store
            .delete(key, Durability::Durable)
            .map_err(io_error)
    }

    /// The host's selected role, or `None` when none has been selected.
    pub fn role(&self) -> io::Result<Option<String>> {
        self.read_role(ROLE_KEY)
    }

    /// Selects `role` for the host, or clears the selection with `None`.
    pub fn set_role(&self, role: Option<&str>) -> io::Result<()> {
        match role {
            Some(role) => self.put_role(ROLE_KEY, role),
            None => self.remove(ROLE_KEY),
        }
    }

    /// The choice of the project whose directory hashes to `hash`:
    /// `None` when it has made none, `Some(None)` when it explicitly follows
    /// the host, `Some(Some(role))` for a role.
    pub fn project(&self, hash: &str) -> io::Result<Option<Option<String>>> {
        Ok(self
            .read_role(&project_key(hash)?)?
            .map(|role| Some(role).filter(|r| !r.is_empty())))
    }

    /// Records the choice of the project whose directory hashes to `hash`:
    /// a role, or with `None` an explicit "follow the host" (an empty
    /// record).
    pub fn set_project(&self, hash: &str, role: Option<&str>) -> io::Result<()> {
        let key = project_key(hash)?;
        match role {
            Some(role) => self.put_role(&key, role),
            None => self
                .store
                .put(&key, b"", Durability::Durable)
                .map_err(io_error),
        }
    }

    /// Removes the choice of the project whose directory hashes to `hash`,
    /// so the caller's default applies again.
    pub fn clear_project(&self, hash: &str) -> io::Result<()> {
        self.remove(&project_key(hash)?)
    }

    /// The whole selection, or `None` when nothing has been selected.
    pub fn current(&self) -> io::Result<Option<Selection>> {
        let selected_role = self.role()?;
        let mut projects = BTreeMap::new();
        for key in self.store.list(PROJECT_PREFIX).map_err(io_error)? {
            let Some(hash) = key.strip_prefix(PROJECT_PREFIX) else {
                continue;
            };
            if !valid_project_hash(hash) {
                continue;
            }
            // Removed since the listing: the project has no choice.
            if let Some(role) = self.read_role(&key)? {
                projects.insert(hash.to_string(), Some(role).filter(|r| !r.is_empty()));
            }
        }
        if selected_role.is_none() && projects.is_empty() {
            return Ok(None);
        }
        Ok(Some(Selection {
            selected_role,
            projects,
        }))
    }
}

/// The selection stored at `dir`, or `None` when nothing has been selected.
pub fn load(dir: &Path) -> io::Result<Option<Selection>> {
    SelectionFile::new(dir.to_path_buf()).current()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(c: char) -> String {
        c.to_string().repeat(64)
    }

    #[test]
    fn nothing_selected_is_none_and_fields_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let sel = SelectionFile::new(dir_in(&dir.path().join("nested")));
        assert_eq!(sel.current().unwrap(), None);
        assert!(!sel.path().exists(), "a read must not create the store");
        sel.set_role(Some("Engineer")).unwrap();
        sel.set_project(&hash('a'), Some("Writer")).unwrap();
        assert_eq!(sel.role().unwrap().as_deref(), Some("Engineer"));
        assert_eq!(
            sel.project(&hash('a')).unwrap(),
            Some(Some("Writer".to_string()))
        );
        assert_eq!(sel.project(&hash('b')).unwrap(), None);
        assert_eq!(
            load(sel.path()).unwrap(),
            Some(Selection {
                selected_role: Some("Engineer".to_string()),
                projects: BTreeMap::from([(hash('a'), Some("Writer".to_string()))]),
            })
        );
        // An explicit "follow the host" is a choice, distinct from none.
        sel.set_project(&hash('a'), None).unwrap();
        assert_eq!(sel.project(&hash('a')).unwrap(), Some(None));
        sel.set_role(None).unwrap();
        assert_eq!(
            sel.current().unwrap(),
            Some(Selection {
                selected_role: None,
                projects: BTreeMap::from([(hash('a'), None)]),
            })
        );
        sel.clear_project(&hash('a')).unwrap();
        assert_eq!(sel.project(&hash('a')).unwrap(), None);
        assert_eq!(sel.current().unwrap(), None);
    }

    #[test]
    fn invalid_input_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sel = SelectionFile::new(dir_in(dir.path()));
        for err in [
            sel.set_role(Some("")).unwrap_err(),
            sel.set_role(Some("a\0b")).unwrap_err(),
            sel.set_project("ABC", Some("Writer")).unwrap_err(),
            sel.project(&hash('A')).unwrap_err(),
        ] {
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        }
    }

    #[test]
    fn a_damaged_field_is_an_error_not_an_empty_selection() {
        let dir = tempfile::tempdir().unwrap();
        let sel = SelectionFile::new(dir_in(dir.path()));
        sel.set_role(Some("Engineer")).unwrap();
        let path = FileStore::new(sel.path()).path_of(ROLE_KEY).unwrap();
        std::fs::write(&path, b"{not a record").unwrap();
        assert_eq!(sel.role().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// Two handles change different fields in the order that lost an update
    /// with the whole-file `selection.json`: both changes survive.
    #[test]
    fn changes_to_different_fields_never_overwrite_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let cli = SelectionFile::new(dir_in(dir.path()));
        let server = SelectionFile::new(dir_in(dir.path()));
        let _ = cli.current().unwrap();
        let _ = server.current().unwrap();
        cli.set_role(Some("Engineer")).unwrap();
        server.set_project(&hash('c'), Some("Writer")).unwrap();
        let both = cli.current().unwrap().unwrap();
        assert_eq!(both.selected_role.as_deref(), Some("Engineer"));
        assert_eq!(both.projects[&hash('c')].as_deref(), Some("Writer"));
    }

    /// The planted negative: the same interleaving through a whole-file
    /// read-modify-write (what `selection::store` did before 3.0.0) loses
    /// the first change. This is the defect the per-field records remove.
    #[test]
    fn the_whole_file_pattern_loses_a_concurrent_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selection.json");
        std::fs::write(&path, b"{}").unwrap();
        let read =
            || -> Selection { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };
        let write = |s: &Selection| std::fs::write(&path, serde_json::to_vec(s).unwrap()).unwrap();
        let mut cli = read();
        let mut server = read();
        cli.selected_role = Some("Engineer".to_string());
        write(&cli);
        server
            .projects
            .insert(hash('c'), Some("Writer".to_string()));
        write(&server);
        let after = read();
        assert_eq!(after.selected_role, None, "the CLI's change is lost");
        assert!(after.projects.contains_key(&hash('c')));
    }

    const CHILD_DIR: &str = "TERRAPHIM_SELECTION_TEST_DIR";
    const CHILD_FIELD: &str = "TERRAPHIM_SELECTION_TEST_FIELD";

    /// One of the writer processes of the test below.
    #[test]
    #[ignore = "child process of concurrent_processes_on_different_fields_lose_nothing"]
    fn selection_writer_child() {
        let dir = PathBuf::from(std::env::var(CHILD_DIR).expect("run by its parent"));
        let field = std::env::var(CHILD_FIELD).expect("run by its parent");
        let sel = SelectionFile::new(dir);
        for i in 0..500 {
            let value = format!("{field}-{i}");
            if field == "role" {
                sel.set_role(Some(&value)).unwrap();
            } else {
                sel.set_project(&field, Some(&value)).unwrap();
            }
        }
    }

    /// Three processes each write their own field 500 times while this one
    /// reads the whole selection in a loop: every read is whole, and every
    /// field ends at its writer's last value.
    #[test]
    fn concurrent_processes_on_different_fields_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sel_dir = dir_in(dir.path());
        let fields = ["role".to_string(), hash('d'), hash('e')];
        let mut children: Vec<_> = fields
            .iter()
            .map(|field| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "selection::tests::selection_writer_child",
                        "--ignored",
                        "--test-threads=1",
                    ])
                    .env(CHILD_DIR, &sel_dir)
                    .env(CHILD_FIELD, field)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let sel = SelectionFile::new(sel_dir.clone());
        let mut reads = 0usize;
        loop {
            let done = children.iter_mut().all(|c| c.try_wait().unwrap().is_some());
            if let Some(s) = sel.current().unwrap() {
                if let Some(role) = &s.selected_role {
                    assert!(role.starts_with("role-"), "{role}");
                }
                for (h, role) in &s.projects {
                    assert!(role.as_deref().unwrap().starts_with(h.as_str()));
                }
            }
            reads += 1;
            if done {
                break;
            }
        }
        for mut c in children {
            assert!(c.wait().unwrap().success());
        }
        let last = sel.current().unwrap().unwrap();
        assert_eq!(last.selected_role.as_deref(), Some("role-499"));
        assert_eq!(
            last.projects[&hash('d')],
            Some(format!("{}-499", hash('d')))
        );
        assert_eq!(
            last.projects[&hash('e')],
            Some(format!("{}-499", hash('e')))
        );
        assert!(reads > 1);
    }
}
