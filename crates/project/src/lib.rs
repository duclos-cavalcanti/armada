use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub root: PathBuf,
}

impl Project {
    pub const CONFIG: &'static str = "fleet.toml";

    pub fn find(start: Option<&Path>) -> Result<Self> {
        let start = match start {
            Some(dir) => std::fs::canonicalize(dir).map_err(|e| anyhow!("-C {}: {e}", dir.display()))?,
            None => std::env::current_dir()?,
        };
        start
            .ancestors()
            .find(|dir| dir.join(Self::CONFIG).is_file())
            .map(|root| Self { root: root.to_path_buf() })
            .ok_or_else(|| {
                anyhow!(
                    "not inside a fleet project: no {} in {} or any parent — cd into projects/<name>, or pass -C projects/<name>",
                    Self::CONFIG,
                    start.display()
                )
            })
    }

    pub fn config(&self) -> PathBuf {
        self.root.join(Self::CONFIG)
    }

    pub fn runtime(&self) -> PathBuf {
        self.root.join(".fleet")
    }

    pub fn scratch(&self) -> PathBuf {
        self.runtime().join("tmp")
    }

    pub fn socket(&self) -> String {
        self.runtime().join("fleetd.sock").to_string_lossy().into_owned()
    }

    pub fn ledger(&self) -> String {
        self.runtime().join("ledger.db").to_string_lossy().into_owned()
    }

    pub fn telemetry_db(&self) -> String {
        self.runtime().join("telemetry.db").to_string_lossy().into_owned()
    }

    pub fn log(&self) -> PathBuf {
        self.runtime().join("fleetd.log")
    }

    pub fn resolve(&self, path: &str) -> String {
        self.root.join(path).to_string_lossy().into_owned()
    }

    pub fn checkout(&self) -> Result<String> {
        let path = self
            .layout()?
            .get("project")
            .and_then(|p| p.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_owned();
        Ok(self.resolve(&path))
    }

    pub fn tender(&self) -> Result<String> {
        let path = self.config();
        self.layout()?
            .get("tender")
            .and_then(|t| t.as_str())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("no tender in {}", path.display()))
    }

    fn layout(&self) -> Result<toml::Value> {
        let path = self.config();
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

pub fn review_dir(checkout: &Path) -> PathBuf {
    checkout.parent().unwrap_or(Path::new(".")).join("review")
}

pub fn parse_args(mut args: Vec<String>) -> Result<(Option<PathBuf>, Vec<String>)> {
    if args.first().map(String::as_str) != Some("-C") {
        return Ok((None, args));
    }
    args.remove(0);
    if args.is_empty() {
        return Err(anyhow!("-C needs a directory"));
    }
    let dir = PathBuf::from(args.remove(0));
    Ok((Some(dir), args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_is_the_nearest_folder_holding_fleet_toml() {
        let tmp = std::env::temp_dir().join(format!("project-find-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let deep = tmp.join("projects/p/chore-X-1-foo/src");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(tmp.join("projects/p/fleet.toml"), "").unwrap();
        let root = std::fs::canonicalize(tmp.join("projects/p")).unwrap();

        let p = Project::find(Some(&deep)).unwrap();
        assert_eq!(p.root, root, "found from a worktree, any depth down");
        assert!(p.socket().ends_with("projects/p/.fleet/fleetd.sock"));
        assert!(p.ledger().ends_with("projects/p/.fleet/ledger.db"));

        let e = Project::find(Some(&tmp)).unwrap_err().to_string();
        assert!(e.contains("not inside a fleet project"), "{e}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn checkout_and_tender_read_the_layout_keys() {
        let tmp = std::env::temp_dir().join(format!("project-layout-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("fleet.toml"), "tender = \"PROJ-1\"\n[project]\npath = \"checkout\"\n").unwrap();
        let p = Project { root: std::fs::canonicalize(&tmp).unwrap() };

        assert!(p.checkout().unwrap().ends_with("/checkout"));
        assert_eq!(p.tender().unwrap(), "PROJ-1");
        assert_eq!(review_dir(Path::new(&p.checkout().unwrap())), p.root.join("review"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn checkout_defaults_to_main_and_an_absolute_path_replaces_root() {
        let tmp = std::env::temp_dir().join(format!("project-default-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("fleet.toml"), "").unwrap();
        let p = Project { root: std::fs::canonicalize(&tmp).unwrap() };

        assert_eq!(p.checkout().unwrap(), p.root.join("main").to_string_lossy());
        assert_eq!(p.resolve("/abs/checkout"), "/abs/checkout");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_args_splits_a_leading_dir_flag() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (dir, rest) = parse_args(args(&["-C", "projects/p", "status", "--x"])).unwrap();
        assert_eq!((dir.unwrap(), rest), (PathBuf::from("projects/p"), args(&["status", "--x"])));
        assert_eq!(parse_args(args(&["status"])).unwrap(), (None, args(&["status"])));
        assert!(parse_args(args(&["-C"])).is_err());
    }
}
