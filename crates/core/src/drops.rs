//! Files dropped on a portal. A terminal pastes the path of each file
//! dropped on it. In a portal, that path names a file of this machine,
//! which the host may not have: [`rewrite`] copies such files to the host,
//! over the SSH connection of the link, and pastes their paths there
//! instead. Only pastes made up entirely of local file paths qualify.

use std::ffi::OsStr;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::host::{Host, checked_output};

/// Where the host keeps dropped files, under its home, each drop in a
/// directory of its own, and for how many days.
const DROPS_DIR: &str = ".cache/agent-mux/drops";
const KEEP_DAYS: u32 = 7;

/// The paste the host gets for `paste`: the same, with the paths of files
/// that only this machine has replaced by the paths of their copies there.
pub fn rewrite(host: &Host, paste: Vec<u8>) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&paste) else {
        return paste;
    };
    let Some(words) = local_paths(text) else {
        return paste;
    };
    let paths: Vec<&str> = words.iter().map(|word| word.path.as_str()).collect();
    match send(host, &paths) {
        Ok(sent) => replace(text, &words, &sent).into_bytes(),
        Err(_) => paste,
    }
}

/// A word of a paste, where it is, and the path it names.
#[derive(Debug, PartialEq, Eq)]
struct Word {
    range: Range<usize>,
    path: String,
}

/// The words of `text`, read as a shell reads them, when each is the
/// absolute path of a regular file on this machine.
fn local_paths(text: &str) -> Option<Vec<Word>> {
    let words = shell_words(text)?;
    let all_local = !words.is_empty()
        && words
            .iter()
            .all(|word| word.path.starts_with('/') && Path::new(&word.path).is_file());
    all_local.then_some(words)
}

/// Splits `text` into words as a shell does: a backslash keeps the next
/// character, quotes keep what they hold. None when a quote does not end.
fn shell_words(text: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, _)) = chars.peek() {
        if chars.next_if(|(_, c)| c.is_whitespace()).is_some() {
            continue;
        }
        let mut path = String::new();
        let mut end = start;
        while let Some((at, c)) = chars.next_if(|(_, c)| !c.is_whitespace()) {
            end = at + c.len_utf8();
            match c {
                '\\' => {
                    let (at, escaped) = chars.next()?;
                    end = at + escaped.len_utf8();
                    path.push(escaped);
                }
                '\'' => loop {
                    let (at, quoted) = chars.next()?;
                    end = at + quoted.len_utf8();
                    if quoted == '\'' {
                        break;
                    }
                    path.push(quoted);
                },
                '"' => loop {
                    let (at, quoted) = chars.next()?;
                    end = at + quoted.len_utf8();
                    match quoted {
                        '"' => break,
                        '\\' if chars.peek().is_some_and(|(_, c)| "\\\"$`".contains(*c)) => {
                            path.push(chars.next()?.1);
                        }
                        _ => path.push(quoted),
                    }
                },
                _ => path.push(c),
            }
        }
        words.push(Word {
            range: start..end,
            path,
        });
    }
    Some(words)
}

/// `text` with each word that has a new path replaced by it, written as a
/// terminal writes a dropped path.
fn replace(text: &str, words: &[Word], paths: &[Option<String>]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (word, path) in words.iter().zip(paths) {
        let Some(path) = path else { continue };
        out.push_str(&text[at..word.range.start]);
        out.push_str(&escape(path));
        at = word.range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// `path` with a backslash before each character a shell would read.
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_whitespace() || "\\()[]{}<>\"'`!#$&;|*?".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Copies to `host` the files of `paths` it does not have, and returns the
/// path of each copy there, or none for a path the host has.
fn send(host: &Host, paths: &[&str]) -> Result<Vec<Option<String>>> {
    // One round trip: the drops directory, and which paths the host has.
    // Drops from before the last days go. It runs over SSH, as the copy
    // does, whose timeouts end it on a lost connection: input waits for it.
    let script = format!(
        r#"drops="$HOME/{DROPS_DIR}"
mkdir -p "$drops" && find "$drops" -mindepth 1 -maxdepth 1 -mtime +{KEEP_DAYS} -exec rm -rf {{}} +
printf '%s\n' "$drops"
for path; do if [ -e "$path" ]; then echo 1; else echo 0; fi; done"#
    );
    let args = ["-c", &script, "sh"]
        .into_iter()
        .chain(paths.iter().copied());
    let listing = checked_output(host.command("sh", args), "sh")?;
    let mut lines = listing.lines();
    let drops = lines.next().context("no drops directory")?;
    let missing: Vec<bool> = lines.map(|line| line == "0").collect();
    if missing.len() != paths.len() {
        bail!("the host did not say which files it has");
    }
    let id = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f").to_string();
    let mut sent = vec![None; paths.len()];
    // Each directory holds one file of a name, so each keeps its name.
    let mut batches: Vec<Vec<usize>> = Vec::new();
    for (index, path) in paths
        .iter()
        .enumerate()
        .filter(|(index, _)| missing[*index])
    {
        let name = file_name(path);
        let free = batches
            .iter_mut()
            .find(|batch| batch.iter().all(|&other| file_name(paths[other]) != name));
        match free {
            Some(batch) => batch.push(index),
            None => batches.push(vec![index]),
        }
    }
    for (number, batch) in batches.iter().enumerate() {
        let dir = match number {
            0 => format!("{drops}/{id}"),
            _ => format!("{drops}/{id}-{number}"),
        };
        copy(host, batch.iter().map(|&index| paths[index]), &dir)?;
        for &index in batch {
            sent[index] = Some(format!("{dir}/{}", file_name(paths[index])));
        }
    }
    Ok(sent)
}

fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

/// Copies the files in `paths` into `dir` on `host` as one tar stream.
fn copy<'a>(host: &Host, paths: impl Iterator<Item = &'a str>, dir: &str) -> Result<()> {
    let mut tar = Command::new("tar");
    // No macOS metadata files beside the copies.
    tar.env("COPYFILE_DISABLE", "1").arg("-cf").arg("-");
    for path in paths {
        let path = Path::new(path.trim_end_matches('/'));
        let parent = path.parent().unwrap_or(Path::new("/"));
        let name = path.file_name().unwrap_or(OsStr::new("."));
        tar.arg("-C").arg(parent).arg(name);
    }
    let mut tar = tar
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start tar")?;
    let stream = tar.stdout.take().context("tar output")?;
    let script = r#"mkdir -p "$1" && tar -xf - -C "$1""#;
    let received = host
        .command("sh", ["-c", script, "sh", dir])
        .stdin(stream)
        .stdout(Stdio::null())
        .output()
        .context("copy to the host")?;
    let packed = tar.wait()?;
    if !received.status.success() {
        bail!(
            "copy to {} failed: {}",
            host.name,
            String::from_utf8_lossy(&received.stderr).trim()
        );
    }
    if !packed.success() {
        bail!("tar failed: {packed}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(text: &str) -> Vec<String> {
        shell_words(text)
            .unwrap()
            .into_iter()
            .map(|word| word.path)
            .collect()
    }

    #[test]
    fn words_read_as_a_shell_reads_them() {
        assert_eq!(
            paths(r"/a/b\ c.png /d/e\(1\).txt"),
            ["/a/b c.png", "/d/e(1).txt"]
        );
        assert_eq!(
            paths(r#"'/a/it''s' "/b/\"q\" \x""#),
            ["/a/its", r#"/b/"q" \x"#]
        );
        assert_eq!(paths("  /a\n"), ["/a"]);
        assert!(shell_words("'/a").is_none());
        assert!(shell_words(r"/a\").is_none());
    }

    #[test]
    fn only_pastes_of_local_files_qualify_for_upload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.png");
        std::fs::write(&file, "x").unwrap();
        let file = escape(file.to_str().unwrap());
        let dir = escape(dir.path().to_str().unwrap());
        assert_eq!(local_paths(&file).unwrap().len(), 1);
        assert!(local_paths(&dir).is_none());
        assert!(local_paths(&format!("{file} {dir}/")).is_none());
        assert!(local_paths(&format!("{file} /no/such/file")).is_none());
        assert!(local_paths(&format!("look at {file}")).is_none());
        assert!(local_paths("").is_none());
    }

    #[test]
    fn new_paths_replace_their_words_and_the_rest_stays() {
        let text = r"/a/b\ c.png /etc/hosts ";
        let words = shell_words(text).unwrap();
        let sent = [Some("/home/dev/d/b c.png".to_string()), None];
        assert_eq!(
            replace(text, &words, &sent),
            r"/home/dev/d/b\ c.png /etc/hosts "
        );
    }

    #[test]
    fn files_arrive_whole_in_their_drop() {
        let from = tempfile::tempdir().unwrap();
        let file = from.path().join("a b.png");
        std::fs::write(&file, "image").unwrap();
        let notes = from.path().join("todo.md");
        std::fs::write(&notes, "todo").unwrap();
        let to = tempfile::tempdir().unwrap();
        let drop = to.path().join("drop");
        let paths = [file.to_str().unwrap(), notes.to_str().unwrap()];
        copy(&Host::local(), paths.into_iter(), drop.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read(drop.join("a b.png")).unwrap(), b"image");
        assert_eq!(std::fs::read(drop.join("todo.md")).unwrap(), b"todo");
    }

    #[test]
    fn a_copy_keeps_the_file_name() {
        assert_eq!(file_name("/a/b/c.png"), "c.png");
    }
}
