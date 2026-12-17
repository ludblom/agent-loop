use std::path::{Path, PathBuf};

pub fn default_private_key() -> PathBuf {
    home().join(".config/agent-loop/app.pem")
}

pub fn default_controller_config() -> PathBuf {
    home().join(".config/agent-loop/config.toml")
}

pub fn default_database() -> PathBuf {
    home().join(".local/share/agent-loop/jobs.db")
}

pub fn target_dir(owner: &str, name: &str) -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home().join(".cache"));
    cache.join("agent-loop/target").join(owner).join(name)
}

pub fn expand_home(path: &Path) -> PathBuf {
    expand(path, &home())
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn expand(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_dir_is_per_repository() {
        let dir = target_dir("ludblom", "poker_player");
        assert!(dir.ends_with("agent-loop/target/ludblom/poker_player"));
        assert_ne!(dir, target_dir("ludblom", "other"));
    }

    #[test]
    fn expands_leading_tilde_only() {
        let home = Path::new("/home/me");
        assert_eq!(expand(Path::new("~/a/b"), home), Path::new("/home/me/a/b"));
        assert_eq!(expand(Path::new("/x/~/y"), home), Path::new("/x/~/y"));
        assert_eq!(expand(Path::new("rel"), home), Path::new("rel"));
    }
}
