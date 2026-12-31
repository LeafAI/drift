//! Tells the model when a shell command did nothing but what a file tool does.
//!
//! File tools show an edit as a diff and are allowed path by path; a shell command is neither. The
//! system prompt says so once, which a model forgets, so the result of such a command says it again.
//!
//! A wrong hint costs more than a missing one: a command with any part that is not understood here,
//! or that a file tool does not do as well, gets none.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FileWork {
    Edit,
    Search,
    Read,
    List,
    /// More than one of reading, searching and listing.
    Look,
}

impl FileWork {
    /// The tool that must be there for the hint to be of use.
    pub(crate) fn tool(self) -> &'static str {
        match self {
            Self::Edit => "file_edit",
            Self::Search => "file_grep",
            Self::Read | Self::Look => "file_read",
            Self::List => "file_glob",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Edit => {
                "A shell command just now made an edit that needs no shell. Use file_edit (or \
                 file_write for a whole file) for that: the user then sees the change as a diff, \
                 and a text that does not match is an error instead of a silent miss."
            }
            Self::Look => {
                "A shell command just now only looked at files. Use file_read, file_grep and \
                 file_glob for that; several can be calls of one reply."
            }
            Self::Search => {
                "A shell command just now only searched files. Use file_grep for that; several searches can be \
                 calls of one reply."
            }
            Self::Read => {
                "A shell command just now only read files. Use file_read for that; several files can be calls \
                 of one reply."
            }
            Self::List => {
                "A shell command just now only listed files. Use file_glob or directory_list for that."
            }
        }
    }
}

/// How many such commands of one kind pass before the hint is given again in the same turn.
const AGAIN_AFTER: usize = 10;

/// Which hints a turn has had.
#[derive(Default)]
pub(crate) struct ShellHints {
    seen: std::collections::HashMap<FileWork, usize>,
}

impl ShellHints {
    /// The hint for `command`, unless one like it was given a short while ago.
    pub(crate) fn observe(
        &mut self,
        command: &str,
        available: impl Fn(&str) -> bool,
    ) -> Option<&'static str> {
        let work = file_work(command).filter(|w| available(w.tool()))?;
        let seen = self.seen.entry(work).or_default();
        *seen += 1;
        (*seen % AGAIN_AFTER == 1).then(|| work.hint())
    }
}

/// What a command did, when it was file work and nothing else.
pub(crate) fn file_work(command: &str) -> Option<FileWork> {
    let (command, scripts) = take_heredocs(command)?;
    let mut scripts = scripts.into_iter();
    let mut found: Option<FileWork> = None;
    for pipeline in split(&command)? {
        let mut from_file = false;
        for (at, part) in pipeline.iter().enumerate() {
            let step = classify(part, at > 0 && from_file, &mut scripts)?;
            match step {
                Step::Nothing if pipeline.len() == 1 => {}
                Step::Nothing => return None,
                Step::Filter => {}
                Step::Work(work) => {
                    from_file = true;
                    found = Some(match (found, work) {
                        (Some(FileWork::Edit), _) | (_, FileWork::Edit) => FileWork::Edit,
                        (Some(before), work) if before != work => FileWork::Look,
                        (_, work) => work,
                    });
                }
            }
        }
    }
    found
}

enum Step {
    /// Has no effect of its own, such as `cd` or `echo`.
    Nothing,
    /// Shortens what the command before it printed.
    Filter,
    Work(FileWork),
}

/// One command, as words without their quotes, and the files its output goes to.
#[derive(Default, Debug)]
struct Command {
    words: Vec<String>,
    writes: bool,
    heredoc: bool,
}

fn classify(
    command: &Command,
    piped: bool,
    scripts: &mut impl Iterator<Item = String>,
) -> Option<Step> {
    let script = if command.heredoc { Some(scripts.next()?) } else { None };
    let (name, args) = command.words.split_first()?;
    let flags: Vec<&str> =
        args.iter().filter(|a| a.starts_with('-') && a.len() > 1).map(String::as_str).collect();
    let operands = args.iter().filter(|a| !a.starts_with('-')).count();
    if command.writes {
        return matches!(name.as_str(), "cat" | "echo" | "printf")
            .then_some(Step::Work(FileWork::Edit));
    }
    if let Some(script) = script {
        let python = matches!(name.as_str(), "python" | "python3") && args == ["-"];
        return (python && only_edits(&script)).then_some(Step::Work(FileWork::Edit));
    }
    // A pattern may stand for many files, and these tools take one.
    let many = |a: &String| a.contains(['*', '?']);
    if matches!(name.as_str(), "cat" | "head" | "tail") && args.iter().any(many)
        || name == "sed" && args.last().is_some_and(many)
    {
        return None;
    }
    let short = |letters: &str| {
        flags.iter().all(|f| !f.starts_with("--") && f[1..].chars().all(|c| letters.contains(c)))
    };
    let count = |f: &&str| f[1..].chars().all(|c| c.is_ascii_digit() || matches!(c, 'n' | 'c'));
    match name.as_str() {
        "cd" | "echo" | "pwd" | "true" | "set" => Some(Step::Nothing),
        "cat" if piped && args.is_empty() => Some(Step::Filter),
        "cat" => (operands > 0 && short("n")).then_some(Step::Work(FileWork::Read)),
        "head" | "tail" if flags.iter().all(count) => {
            // `-n 5` has a number of its own.
            let numbers = args
                .iter()
                .zip(args.iter().skip(1))
                .filter(|(f, _)| matches!(f.as_str(), "-n" | "-c"))
                .count();
            match (operands.saturating_sub(numbers), piped) {
                (0, true) => Some(Step::Filter),
                (0, false) => None,
                _ => Some(Step::Work(FileWork::Read)),
            }
        }
        "sed" if flags.iter().any(|f| f.starts_with("-i")) => Some(Step::Work(FileWork::Edit)),
        "sed" if flags == ["-n"] && operands > 1 => {
            // Only a range of lines, `10,20p`: anything else sed does better.
            let range = args.iter().find(|a| !a.starts_with('-'))?;
            range
                .strip_suffix('p')
                .is_some_and(|r| r.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '$')))
                .then_some(Step::Work(FileWork::Read))
        }
        "grep" | "egrep" | "rg" if !piped => {
            (operands > 1 && short("rnRHEi")).then_some(Step::Work(FileWork::Search))
        }
        "find" => {
            let known = ["-name", "-type", "-path", "-iname", "-maxdepth"];
            flags.iter().all(|f| known.contains(f)).then_some(Step::Work(FileWork::List))
        }
        "ls" => (short("1aA")).then_some(Step::Work(FileWork::List)),
        _ => None,
    }
}

/// Whether a Python script does nothing but change files.
fn only_edits(script: &str) -> bool {
    let writes = [".write(", ".write_text("].iter().any(|w| script.contains(w));
    let more = ["subprocess", "os.system", "urllib", "requests", "socket", "sqlite3", "print("];
    let imports_known = script
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("import ") || l.starts_with("from "))
        .all(|l| {
            l.split([' ', ','])
                .filter(|w| !w.is_empty() && !matches!(*w, "import" | "from"))
                .all(|w| matches!(w, "re" | "pathlib" | "Path" | "os" | "sys"))
        });
    writes && imports_known && more.iter().all(|m| !script.contains(m))
}

/// Takes the bodies of here-documents out of a command. `None` when one has no end.
fn take_heredocs(command: &str) -> Option<(String, Vec<String>)> {
    let (mut rest, mut bodies) = (String::new(), Vec::new());
    let mut lines = command.lines();
    while let Some(line) = lines.next() {
        rest.push_str(line);
        rest.push('\n');
        let mut from = line;
        while let Some(at) = from.find("<<") {
            let after = from[at + 2..].trim_start_matches('-').trim_start();
            let quoted = after.starts_with(['\'', '"', '\\']);
            let end: String = after
                .trim_start_matches(['\'', '"', '\\'])
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if end.is_empty() {
                return None;
            }
            let mut body = String::new();
            loop {
                let line = lines.next()?;
                if line.trim() == end {
                    break;
                }
                body.push_str(line);
                body.push('\n');
            }
            // The shell fills these in, which a file tool does not.
            if !quoted && body.contains(['$', '`']) {
                return None;
            }
            bodies.push(body);
            from = &from[at + 2..];
        }
    }
    Some((rest, bodies))
}

/// Splits a command line into pipelines of commands. `None` for what a plain list of commands does
/// not have: substitutions, loops, subshells, input files.
fn split(line: &str) -> Option<Vec<Vec<Command>>> {
    let mut all = vec![vec![Command::default()]];
    let mut word: Option<String> = None;
    let mut chars = line.chars().peekable();
    // Where the next word goes: to the command, or it names a file or the end of a here-document.
    let mut target = Target::Word;
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let text = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => text.push(c),
                    }
                }
            }
            '"' => {
                let text = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => text.push(chars.next()?),
                        '`' => return None,
                        '$' if chars.peek() == Some(&'(') => return None,
                        c => text.push(c),
                    }
                }
            }
            '\\' => match chars.next()? {
                '\n' => {}
                c => word.get_or_insert_default().push(c),
            },
            '`' | '(' | ')' | '{' | '}' => return None,
            '$' if chars.peek() == Some(&'(') => return None,
            '#' if word.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
            ' ' | '\t' => end_word(&mut all, &mut word, &mut target)?,
            '\n' | ';' => {
                end_word(&mut all, &mut word, &mut target)?;
                all.push(vec![Command::default()]);
            }
            '&' => {
                end_word(&mut all, &mut word, &mut target)?;
                // A single one puts the command in the background.
                chars.next_if_eq(&'&')?;
                all.push(vec![Command::default()]);
            }
            '|' => {
                end_word(&mut all, &mut word, &mut target)?;
                if chars.next_if_eq(&'|').is_some() {
                    all.push(vec![Command::default()]);
                } else {
                    all.last_mut()?.push(Command::default());
                }
            }
            '<' => {
                end_word(&mut all, &mut word, &mut target)?;
                chars.next_if_eq(&'<')?;
                chars.next_if_eq(&'-');
                all.last_mut()?.last_mut()?.heredoc = true;
                target = Target::Heredoc;
            }
            '>' => {
                // `2>` is of errors, which are no part of the work.
                let of_errors = word.as_deref() == Some("2");
                if of_errors {
                    word = None;
                }
                end_word(&mut all, &mut word, &mut target)?;
                chars.next_if_eq(&'>');
                if chars.next_if_eq(&'&').is_some() {
                    chars.next_if(char::is_ascii_digit)?;
                } else {
                    target = if of_errors { Target::Errors } else { Target::Output };
                }
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    end_word(&mut all, &mut word, &mut target)?;
    all.retain(|pipeline| pipeline.len() > 1 || !pipeline[0].words.is_empty());
    all.iter().flatten().all(|c| !c.words.is_empty()).then_some(all)
}

enum Target {
    Word,
    Output,
    Errors,
    Heredoc,
}

fn end_word(
    all: &mut [Vec<Command>],
    word: &mut Option<String>,
    target: &mut Target,
) -> Option<()> {
    let Some(word) = word.take() else { return Some(()) };
    let command = all.last_mut()?.last_mut()?;
    match std::mem::replace(target, Target::Word) {
        Target::Word => command.words.push(word),
        Target::Output => command.writes |= word != "/dev/null",
        // Errors kept in a file are there to be read: more is going on.
        Target::Errors if word != "/dev/null" => return None,
        Target::Errors | Target::Heredoc => {}
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_file_work_is_recognized() {
        for (command, work) in [
            ("cat src/a.rs", FileWork::Read),
            ("cd crates && sed -n 10,20p a.rs; sed -n '30,40p' b.rs", FileWork::Read),
            ("head -n 40 a.rs 2>/dev/null", FileWork::Read),
            ("cat a.rs | head -5", FileWork::Read),
            ("cat \"a b.md\" 2>&1 | tail -n 5", FileWork::Read),
            ("grep -rn 'fn main' src | head -20", FileWork::Search),
            ("rg \"a|b\" src", FileWork::Search),
            ("find . -name '*.rs' -type f | head", FileWork::List),
            ("ls -a crates", FileWork::List),
            ("ls src; cat a.rs", FileWork::Look),
            ("grep -n x a.rs && sed -n 1,5p a.rs && ls", FileWork::Look),
            ("grep -n x a.rs; sed -i '' 's/x*/y/' a.rs", FileWork::Edit),
            ("sed -i '' 's/a/b/' x.rs", FileWork::Edit),
            ("cat > a.txt <<'EOF'\n$(rm -rf x) | `y`\nEOF", FileWork::Edit),
            ("echo done >> notes.md", FileWork::Edit),
            (
                "cd x\npython3 - <<'P'\nimport re\ns=open('a').read()\nopen('a','w').write(s)\nP\n",
                FileWork::Edit,
            ),
        ] {
            assert_eq!(file_work(command), Some(work), "{command}");
        }
    }

    #[test]
    fn whatever_does_more_or_is_not_understood_gets_nothing() {
        for command in [
            "",
            "cargo test",
            "cd x && cargo test 2>&1 | tail -5",
            "git diff | head -50",
            "cat a.rs && cargo build",
            "cat a | wc -l",
            "grep -c x a.rs",
            "grep -rn -A3 x src",
            "ps aux | grep drift",
            "ls -la",
            "find . -name x -delete",
            "find . -name x -exec rm {} +",
            "cat $(which drift)",
            "echo \"$(cat a)\"",
            "for f in *; do cat $f; done",
            "ssh host cat /etc/hosts",
            "sudo cat /etc/x",
            "tail -f log",
            "sed 's/a/b/' x.rs",
            "sed -n '/fn a/,/^}/p' x.rs",
            "cat *.toml",
            "sed -n 1,75p stage-*.md",
            "sed -i '' 's/a/b/' src/*.rs",
            "cat > a <<EOF\n$HOME\nEOF",
            "cat a &",
            "make > build.log",
            "sort < a",
            "cat a 2> errors",
            "echo hello",
            "python3 - <<'P'\nprint(open('a').read())\nP",
            "python3 - <<'P'\nimport json\nopen('a','w').write(json.dumps({}))\nP",
            "python3 - <<'P'\nimport subprocess\nopen('a','w').write('')\nP",
            "cat <<EOF\nnever ends",
            "cat 'never closed",
            "| head",
        ] {
            assert_eq!(file_work(command), None, "{command}");
        }
    }

    #[test]
    fn a_hint_is_given_now_and_then_and_only_for_a_tool_that_is_there() {
        let mut hints = ShellHints::default();
        assert_eq!(hints.observe("cat a", |_| false), None);
        assert!(hints.observe("cat a", |t| t == "file_read").unwrap().contains("file_read"));
        assert!((0..AGAIN_AFTER - 1).all(|_| hints.observe("cat b", |_| true).is_none()));
        assert!(hints.observe("cat c", |_| true).is_some());
        assert!(hints.observe("grep x a", |_| true).unwrap().contains("file_grep"));
    }
}
