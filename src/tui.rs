use crate::{
    cli::{Cli, Repo},
    error::{Error, Result},
    plan::RemoteFile,
};
use inquire::MultiSelect;
use std::io::IsTerminal;

pub fn can_prompt(cli: &Cli) -> bool {
    !cli.dry_run
        && !cli.json
        && !cli.quiet
        && !cli.yes
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
}

struct FileItem(RemoteFile);

impl std::fmt::Display for FileItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.0.path, format_bytes(self.0.size))
    }
}

pub fn prompt_selection(repo: &Repo, files: Vec<RemoteFile>) -> Result<Option<Vec<RemoteFile>>> {
    if files.is_empty() {
        return Ok(Some(files));
    }

    let items: Vec<FileItem> = files.into_iter().map(FileItem).collect();
    let prompt_msg = format!("Select files to download from {}:", repo.full());
    let page_size = 15.min(items.len().max(5));

    let ans = MultiSelect::new(&prompt_msg, items)
        .with_page_size(page_size)
        .with_help_message(
            "↑↓ move, space select/deselect, 'a' toggle all, type to filter, enter confirm",
        )
        .prompt();

    match ans {
        Ok(selected) => Ok(Some(selected.into_iter().map(|item| item.0).collect())),
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(None),
        Err(err) => Err(Error::Prompt(err.to_string())),
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;

    if bytes >= TIB {
        format!("{:.2} TB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_bytes_examples() {
        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.00 MB");
        assert_eq!(format_bytes(4 * 1024 * 1024 * 1024), "4.00 GB");
    }
}
