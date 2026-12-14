use crate::{
    cli::{Cli, Repo},
    error::{Error, Result},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

const ARTIFACTS: &[&str] = &["safetensors", "gguf", "bin", "pt", "pth", "ckpt", "onnx"];
const SHARD_INDEX_SUFFIXES: &[&str] = &[".safetensors.index.json", ".bin.index.json"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub download: Download,
    pub path: String,
    pub selected_by_default: bool,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub url: reqwest::Url,
    pub probe_size: bool,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedFile {
    #[serde(skip)]
    pub download: Download,
    pub remote: String,
    pub size: u64,
    pub destination: PathBuf,
}

#[derive(Debug, Clone)]
struct PatternMatcher {
    patterns: Vec<Pattern>,
}

#[derive(Debug, Clone)]
struct Pattern {
    glob: Option<globset::GlobMatcher>,
    regex: Option<regex::Regex>,
}

impl Pattern {
    fn parse(s: &str) -> Result<Self> {
        let glob = globset::GlobBuilder::new(s)
            .case_insensitive(true)
            .literal_separator(false)
            .build()
            .ok()
            .map(|g| g.compile_matcher());

        let regex = regex::RegexBuilder::new(s)
            .case_insensitive(true)
            .build()
            .ok();

        if glob.is_none() && regex.is_none() {
            return Err(Error::InvalidPattern(s.to_string()));
        }

        Ok(Self { glob, regex })
    }

    fn is_match(&self, path: &str) -> bool {
        if let Some(glob) = &self.glob
            && glob.is_match(path)
        {
            return true;
        }
        if let Some(regex) = &self.regex
            && regex.is_match(path)
        {
            return true;
        }
        false
    }
}

impl PatternMatcher {
    fn new(patterns: &[String]) -> Result<Self> {
        let compiled = patterns
            .iter()
            .map(|p| Pattern::parse(p))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { patterns: compiled })
    }

    fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    fn is_match(&self, path: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(path))
    }
}

pub fn safe_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

pub fn is_artifact(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ARTIFACTS.contains(&ext))
        || SHARD_INDEX_SUFFIXES
            .iter()
            .any(|suffix| path.ends_with(suffix))
}

pub fn part_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

pub fn select_files(files: Vec<RemoteFile>, cli: &Cli) -> Result<Vec<RemoteFile>> {
    let inc = PatternMatcher::new(&cli.include)?;
    let exc = PatternMatcher::new(&cli.exclude)?;
    Ok(files
        .into_iter()
        .filter(|f| {
            let selected = cli.all
                || if inc.is_empty() {
                    f.selected_by_default
                } else {
                    inc.is_match(&f.path)
                };
            selected && !exc.is_match(&f.path)
        })
        .collect())
}
pub fn build_plan(repo: &Repo, files: Vec<RemoteFile>, cli: &Cli) -> Result<Vec<PlannedFile>> {
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    let mut reserved = HashSet::new();
    for f in files {
        if !safe_path(&f.path) {
            return Err(Error::UnsafePath(f.path));
        }
        let rel = if cli.repo_dir {
            PathBuf::from(&repo.owner).join(&repo.name).join(&f.path)
        } else {
            PathBuf::from(Path::new(&f.path).file_name().unwrap())
        };
        if !cli.repo_dir {
            let key = rel.to_string_lossy().into_owned();
            if let Some(first) = seen.insert(key.clone(), f.path.clone()) {
                return Err(Error::Collision {
                    first,
                    second: f.path,
                    name: key,
                });
            }
        }
        // A final file and its temporary sibling must both be unique.
        for path in [part_path(&rel), rel.clone()] {
            if !reserved.insert(path) {
                return Err(Error::OutputConflict(rel.display().to_string()));
            }
        }
        out.push(PlannedFile {
            download: f.download,
            remote: f.path,
            size: f.size,
            destination: cli.output.join(rel),
        });
    }
    if cli.repo_dir {
        for path in &reserved {
            if path
                .ancestors()
                .skip(1)
                .any(|parent| reserved.contains(parent))
            {
                return Err(Error::OutputConflict(path.display().to_string()));
            }
        }
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    fn file(path: &str) -> RemoteFile {
        RemoteFile {
            path: path.into(),
            size: 1,
            selected_by_default: is_artifact(path),
            download: Download {
                url: "https://example.org/file".parse().unwrap(),
                probe_size: false,
                sha256: None,
            },
        }
    }
    #[test]
    fn rejects_partial_and_directory_collisions() {
        for (args, other) in [
            (vec!["wdl", "o/r"], "a.bin.part"),
            (vec!["wdl", "o/r", "--repo-dir"], "a.bin.part/b.bin"),
            (vec!["wdl", "o/r", "--repo-dir"], "a.bin/b.bin"),
        ] {
            let c = cli(&args);
            assert!(matches!(
                build_plan(
                    &c.repo.validate().unwrap(),
                    vec![file("a.bin"), file(other)],
                    &c
                ),
                Err(Error::OutputConflict(_))
            ));
        }
    }
    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }
    #[test]
    fn selection_and_exclusion() {
        let c = cli(&["wdl", "o/r", "-i", "x/**", "-e", "*.bin"]);
        let a = select_files(vec![file("x/a.bin"), file("x/a.gguf")], &c).unwrap();
        assert_eq!(a.len(), 1);
    }
    #[test]
    fn collision() {
        let c = cli(&["wdl", "o/r"]);
        assert!(
            build_plan(
                &c.repo.validate().unwrap(),
                vec![file("a/x.bin"), file("b/x.bin")],
                &c
            )
            .is_err()
        );
    }
    #[test]
    fn repo_layout() {
        let c = cli(&["wdl", "o/r", "--repo-dir", "-o", "out"]);
        let p = build_plan(&c.repo.validate().unwrap(), vec![file("a/x.bin")], &c).unwrap();
        assert_eq!(p[0].destination, PathBuf::from("out/o/r/a/x.bin"));
    }
    #[test]
    fn rejects_traversal() {
        for path in [
            "a/../x", "a/./b", "a//b", "a/", "/b", "a\\b", "C:/x", "a\nb",
        ] {
            assert!(!safe_path(path));
        }
    }
    #[test]
    fn includes_shard_indexes_by_default() {
        let c = cli(&["wdl", "o/r"]);
        let selected = select_files(vec![file("model.safetensors.index.json")], &c).unwrap();
        assert_eq!(selected.len(), 1);
    }
    #[test]
    fn include_quant_patterns() {
        let files = vec![
            file("model-Q4_0.gguf"),
            file("model-Q4_K_M.gguf"),
            file("model-Q4_K_S.gguf"),
            file("model-Q8_0.gguf"),
            file("README.md"),
        ];

        // --include Q4 should match all Q4 variants
        let c_q4 = cli(&["wdl", "o/r", "-i", "Q4"]);
        let sel_q4 = select_files(files.clone(), &c_q4).unwrap();
        let paths_q4: Vec<_> = sel_q4.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths_q4,
            vec!["model-Q4_0.gguf", "model-Q4_K_M.gguf", "model-Q4_K_S.gguf"]
        );

        // --include Q4_K_M should only match that exact quant
        let c_q4km = cli(&["wdl", "o/r", "-i", "Q4_K_M"]);
        let sel_q4km = select_files(files.clone(), &c_q4km).unwrap();
        let paths_q4km: Vec<_> = sel_q4km.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths_q4km, vec!["model-Q4_K_M.gguf"]);

        // Case insensitivity: --include q4_k_m matches Q4_K_M
        let c_lower = cli(&["wdl", "o/r", "-i", "q4_k_m"]);
        let sel_lower = select_files(files.clone(), &c_lower).unwrap();
        let paths_lower: Vec<_> = sel_lower.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths_lower, vec!["model-Q4_K_M.gguf"]);

        // Regex pattern: Q4_K_[MS] matches Q4_K_M and Q4_K_S
        let c_regex = cli(&["wdl", "o/r", "-i", "Q4_K_[MS]"]);
        let sel_regex = select_files(files, &c_regex).unwrap();
        let paths_regex: Vec<_> = sel_regex.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths_regex, vec!["model-Q4_K_M.gguf", "model-Q4_K_S.gguf"]);
    }
}
