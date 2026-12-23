//! Files dropped on a portal. A terminal pastes the path of each file
//! dropped on it. In a portal, that path names a file of this machine,
//! which the host may not have: a transfer copies such files to the host,
//! over the SSH connection of the link, and pastes their paths there
//! instead. Only pastes made up entirely of local file paths qualify.

mod transfer;
mod upload;

pub use upload::Target;
pub(crate) use upload::Upload;

use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use self::transfer::Transfer;

use agent_mux_core::host::Host;

/// Where the host keeps dropped files, under its home, each drop in a
/// directory of its own, and for how many days.
const DROPS_DIR: &str = ".cache/agent-mux/drops";
const KEEP_DAYS: u32 = 7;

struct Delivery {
    paste: String,
    same_pane: bool,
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

fn send(
    host: &Host,
    session: &str,
    text: &str,
    words: &[Word],
    transfer: &Transfer,
) -> Result<Delivery> {
    let paths: Vec<_> = words.iter().map(|word| word.path.as_str()).collect();
    // Check the pane on the same round trips as the lookup and copy.
    // Another client may change windows without a local keystroke.
    let script = format!(
        r#"drops="$HOME/{DROPS_DIR}"
tmux display-message -p -t "$1:" '#{{pane_id}}' 2>/dev/null || echo
shift
mkdir -p "$drops" || exit 1
find "$drops" -mindepth 1 -maxdepth 1 -mtime +{KEEP_DAYS} -exec rm -rf {{}} +
printf '%s\n' "$drops"
for path; do if [ -e "$path" ]; then echo 1; else echo 0; fi; done"#
    );
    let args = ["-c", &script, "sh", session]
        .into_iter()
        .chain(paths.iter().copied());
    let listing = transfer.run(host.command("sh", args), None)?;
    let mut lines = listing.lines();
    let pane = lines.next().context("no pane")?;
    let mut same_pane = !pane.is_empty();
    let drops = lines.next().context("no drops directory")?;
    let missing: Vec<bool> = lines.map(|line| line == "0").collect();
    if missing.len() != paths.len() {
        bail!("the host did not say which files it has");
    }
    let id = chrono::Local::now().format("%Y%m%d-%H%M%S%.9f").to_string();
    let mut sent = vec![None; paths.len()];
    // Each directory holds one file of a name, so each keeps its name.
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut size = 0;
    for (index, path) in paths
        .iter()
        .enumerate()
        .filter(|(index, _)| missing[*index])
    {
        size += std::fs::metadata(path)?.len();
        let name = file_name(path);
        let free = batches
            .iter_mut()
            .find(|batch| batch.iter().all(|&other| file_name(paths[other]) != name));
        match free {
            Some(batch) => batch.push(index),
            None => batches.push(vec![index]),
        }
    }
    if !batches.is_empty() {
        transfer.begin_copy(size);
    }
    for (number, batch) in batches.iter().enumerate() {
        let dir = match number {
            0 => format!("{drops}/{id}"),
            _ => format!("{drops}/{id}-{number}"),
        };
        let current = copy(
            host,
            batch.iter().map(|&index| paths[index]),
            &dir,
            session,
            transfer,
        )?;
        same_pane &= pane == current.trim();
        for &index in batch {
            sent[index] = Some(format!("{dir}/{}", file_name(paths[index])));
        }
    }
    Ok(Delivery {
        paste: replace(text, words, &sent),
        same_pane,
    })
}

fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

/// Copies the files in `paths` into `dir` on `host` as one tar stream.
fn copy<'a>(
    host: &Host,
    paths: impl Iterator<Item = &'a str>,
    dir: &str,
    session: &str,
    transfer: &Transfer,
) -> Result<String> {
    let mut tar = Command::new("tar");
    // No macOS metadata files beside the copies.
    tar.env("COPYFILE_DISABLE", "1")
        .args(["--no-recursion", "-cf", "-"]);
    for path in paths {
        let parent = Path::new(path).parent().context("missing parent")?;
        tar.arg("-C")
            .arg(parent)
            .arg(format!("./{}", file_name(path)));
    }
    let mut tar = tar
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start tar")?;
    let mut stream = tar.stdout.take().context("tar output")?;
    let script = r#"mkdir -m 700 "$1" || exit 1
trap 'rm -rf -- "$1"' EXIT
trap 'exit 1' HUP INT TERM
tar -xf - -C "$1" || exit 1
trap - EXIT
tmux display-message -p -t "$2:" '#{pane_id}' 2>/dev/null || echo"#;
    let received = transfer.run(
        host.command("sh", ["-c", script, "sh", dir, session]),
        Some(&mut stream),
    );
    if received.is_err() {
        let _ = tar.kill();
    }
    if !tar.wait()?.success() {
        bail!("tar failed");
    }
    received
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
        copy(
            &Host::local(),
            paths.into_iter(),
            drop.to_str().unwrap(),
            "missing",
            &Transfer::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(drop.join("a b.png")).unwrap(), b"image");
        assert_eq!(std::fs::read(drop.join("todo.md")).unwrap(), b"todo");
    }

    #[test]
    fn a_copy_keeps_the_file_name() {
        assert_eq!(file_name("/a/b/c.png"), "c.png");
    }
}
