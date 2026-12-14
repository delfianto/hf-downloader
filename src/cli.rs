use crate::error::{Error, Result};
use clap::Parser;
use std::path::PathBuf;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "wdl",
    version,
    about = "Download Hugging Face and Civitai model files directly"
)]
pub struct Cli {
    /// Hugging Face OWNER/REPO, Civitai model ID, civitai:ID or Civitai URL
    pub repo: RepoArg,
    #[arg(short, long, default_value = ".")]
    pub output: PathBuf,
    /// Use OUTPUT/OWNER/REPO or OUTPUT/civitai/VERSION_ID
    #[arg(long)]
    pub repo_dir: bool,
    #[arg(short = 'r', long, default_value = "main")]
    pub revision: String,
    /// Include files matching pattern or regex (e.g. 'Q4', 'Q4_K_M', '*.gguf')
    #[arg(short = 'i', long)]
    pub include: Vec<String>,
    /// Exclude files matching pattern or regex (e.g. '*.bin', 'Q4_0')
    #[arg(short = 'e', long)]
    pub exclude: Vec<String>,
    /// Include all repository files instead of default model artifacts
    #[arg(long)]
    pub all: bool,
    /// Hugging Face bearer token
    #[arg(short = 't', long, env = "HF_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    /// Civitai bearer key (also reads CIVITAI_API_KEY or CIVITAI_TOKEN)
    #[arg(long)]
    pub civitai_api_key: Option<String>,
    /// Override the selected provider's API origin
    #[arg(long)]
    pub endpoint: Option<String>,
    #[arg(short = 'j', long, value_parser = parse_positive_usize)]
    pub jobs: Option<usize>,
    /// Concurrent HTTP range requests per file
    #[arg(short = 'p', long, value_parser = parse_positive_usize)]
    pub parts: Option<usize>,
    /// Read settings from this TOML file instead of the default config path
    #[arg(long)]
    pub config: Option<PathBuf>,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub json: bool,
    #[arg(long)]
    pub quiet: bool,
    /// Force interactive selection prompt
    #[arg(long)]
    pub interactive: bool,
    /// Non-interactive mode: download all matching files without prompting
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Clone)]
pub struct RepoArg(pub String);
impl std::str::FromStr for RepoArg {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self(s.into()))
    }
}
#[derive(Debug, Clone)]
pub struct Repo {
    pub owner: String,
    pub name: String,
}
impl RepoArg {
    pub fn validate(&self) -> Result<Repo> {
        let Some((owner, name)) = self.0.split_once('/') else {
            return Err(Error::InvalidRepo(self.0.clone()));
        };
        if [owner, name].iter().any(|s| {
            s.is_empty()
                || *s == "."
                || s.contains("..")
                || s.contains(['/', '\\', ':'])
                || s.chars().any(char::is_control)
        }) {
            return Err(Error::InvalidRepo(self.0.clone()));
        }
        Ok(Repo {
            owner: owner.into(),
            name: name.into(),
        })
    }
}
impl Repo {
    pub fn full(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

fn parse_positive_usize(value: &str) -> std::result::Result<usize, String> {
    match value.parse() {
        Ok(0) | Err(_) => Err("must be a positive integer".into()),
        Ok(value) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults() {
        let c = Cli::try_parse_from(["wdl", "a/b"]).unwrap();
        assert_eq!(c.revision, "main");
        assert_eq!(c.jobs, None);
        assert_eq!(c.parts, None);
        assert_eq!(c.output, PathBuf::from("."));
    }
    #[test]
    fn rejects_bad_repo() {
        assert!(RepoArg("a/b/c".into()).validate().is_err());
    }
}
