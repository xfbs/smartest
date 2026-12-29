//! The config file of a workspace: `smartest.toml` in its directory, or
//! `.config/smartest.toml`.

use crate::context::Env;
use anyhow::{Context as _, Result, bail};
use std::path::Path;
use toml::Table;

/// Where the config file can be, from the directory of the workspace.
pub const FILES: [&str; 2] = ["smartest.toml", ".config/smartest.toml"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// The variables that tests get: the defaults and what the file adds.
    pub env: Env,
}

/// The names in the list `key` of `table`. Nothing if it is not there.
fn names(table: &Table, key: &str) -> Result<Vec<String>> {
    let Some(value) = table.get(key) else { return Ok(Vec::new()) };
    let list = value.as_array().with_context(|| format!("env.{key} is not a list"))?;
    let mut names = Vec::new();
    for name in list {
        let name =
            name.as_str().with_context(|| format!("env.{key} has an entry that is no string"))?;
        if name.is_empty() || name.contains('=') {
            bail!("env.{key}: {name:?} is not the name of a variable");
        }
        names.push(name.to_string());
    }
    Ok(names)
}

/// A key that is not known is more likely a typo than a plan.
fn only(table: &Table, known: &[&str], place: &str) -> Result<()> {
    match table.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => bail!("unknown key {key} in {place}, expected one of: {}", known.join(", ")),
        None => Ok(()),
    }
}

pub fn parse(text: &str) -> Result<Config> {
    let table: Table = text.parse()?;
    only(&table, &["env"], "the file")?;
    let mut config = Config::default();
    if let Some(env) = table.get("env") {
        let env = env.as_table().context("env is not a table")?;
        only(env, &["pass", "hash"], "[env]")?;
        config.env.pass.extend(names(env, "pass")?);
        config.env.hash.extend(names(env, "hash")?);
    }
    Ok(config)
}

/// The config of the workspace in `dir`: that of its config file, or the
/// defaults.
pub fn load(dir: &Path) -> Result<Config> {
    let found: Vec<_> =
        FILES.iter().map(|file| dir.join(file)).filter(|path| path.is_file()).collect();
    match found.as_slice() {
        [] => Ok(Config::default()),
        [path] => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            parse(&text).with_context(|| format!("in {}", path.display()))
        }
        _ => bail!("there is both a {} and a {}", FILES[0], FILES[1]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::Repo;

    #[test]
    fn the_file_adds_to_the_defaults() {
        let config =
            parse("[env]\npass = [\"SSH_AUTH_SOCK\"]\nhash = [\"DATABASE_URL\", \"MYAPP_*\"]\n")
                .unwrap();
        let defaults = Env::default();
        assert_eq!(config.env.pass[..defaults.pass.len()], defaults.pass);
        assert_eq!(config.env.pass[defaults.pass.len()..], ["SSH_AUTH_SOCK"]);
        assert_eq!(config.env.hash[defaults.hash.len()..], ["DATABASE_URL", "MYAPP_*"]);
        // Each part can be left out.
        assert_eq!(parse("").unwrap(), Config::default());
        assert_eq!(parse("[env]\n").unwrap(), Config::default());
        assert_eq!(parse("[env]\nhash = []\n").unwrap(), Config::default());
    }

    #[test]
    fn mistakes_are_errors() {
        let error = |text: &str| format!("{:#}", parse(text).unwrap_err());
        assert!(error("[env]\npas = []\n").contains("unknown key pas in [env]"));
        assert!(error("[environment]\n").contains("unknown key environment"));
        assert!(error("[env]\nhash = \"A\"\n").contains("env.hash is not a list"));
        assert!(error("[env]\nhash = [1]\n").contains("no string"));
        assert!(error("[env]\nhash = [\"A=b\"]\n").contains("not the name of a variable"));
        assert!(error("env = 1\n").contains("env is not a table"));
        assert!(parse("[env\n").is_err());
    }

    #[test]
    fn load_finds_the_file_in_either_place() {
        let repo = Repo::new();
        assert_eq!(load(&repo.0).unwrap(), Config::default());
        repo.write(".config/smartest.toml", "[env]\nhash = [\"A\"]\n");
        assert_eq!(load(&repo.0).unwrap().env.hash.last().unwrap(), "A");
        repo.write("smartest.toml", "[env]\nhash = [\"B\"]\n");
        assert!(format!("{:#}", load(&repo.0).unwrap_err()).contains("both"));
        std::fs::remove_file(repo.0.join(".config/smartest.toml")).unwrap();
        assert_eq!(load(&repo.0).unwrap().env.hash.last().unwrap(), "B");
        repo.write("smartest.toml", "[env]\nhash = 1\n");
        let error = format!("{:#}", load(&repo.0).unwrap_err());
        assert!(error.contains("smartest.toml") && error.contains("not a list"), "{error}");
    }
}
