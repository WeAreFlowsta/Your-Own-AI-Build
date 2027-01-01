//! Your Own AI: commands the person always wants to be asked about in a folder ("git push", "rm"),
//! whatever the permission mode and whatever was allowed before.
//! Reading a script is generous here: a question too many costs a click, one too few is the promise broken.

use crate::permission::bash_command_splitting::{try_parse_shell, unwrap_wrappers};
use crate::permission::policy::{head_is_exec_vehicle, normalized_command_head};
use std::collections::HashSet;
use tree_sitter::Node;

/// The first of `rules` (in alphabetical order) that `cmd` would run, if any.
pub(crate) fn asked_first(cmd: &str, rules: &HashSet<String>) -> Option<String> {
    if rules.is_empty() {
        return None;
    }
    let mut commands = Vec::new();
    // A script that cannot be read here, or one that hands text to a program that runs it
    // (`sudo`, `bash -c`, `xargs`, a script fed to python), is searched word by word.
    let mut search_words = true;
    if let Some(tree) = try_parse_shell(cmd) {
        search_words = tree.root_node().has_error();
        collect_commands(tree.root_node(), cmd, &mut commands);
    }
    search_words |= commands.iter().any(|words| {
        let words = peeled(words);
        head_is_exec_vehicle(words)
            || normalized_command_head(words)
                .is_some_and(|head| RUNS_ITS_WORDS.contains(&head.as_str()))
    });
    let loose = if search_words {
        loose_words(cmd)
    } else {
        Vec::new()
    };

    let mut rules: Vec<&String> = rules.iter().collect();
    rules.sort();
    rules
        .into_iter()
        .find(|rule| {
            let rule: Vec<&str> = rule.split_whitespace().collect();
            !rule.is_empty()
                && (commands.iter().any(|words| runs(&rule, peeled(words)))
                    || (0..loose.len())
                        .any(|i| loose.get(i..).is_some_and(|rest| runs(&rule, rest))))
        })
        .cloned()
}

/// Programs that run the words they are given and are not in the shared list of such programs.
const RUNS_ITS_WORDS: &[&str] = &[
    "eval",
    "parallel",
    "script",
    "time",
    "nohup",
    "trap",
    "start",
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
    "busybox",
];

/// Without the words in front that only change how a command runs (`env X=1`, `timeout 30`, `command`).
fn peeled(words: &[String]) -> &[String] {
    let mut words = unwrap_wrappers(words);
    while let Some(head) = words.first()
        && matches!(head.as_str(), "command" | "exec" | "builtin")
        && words.len() > 1
    {
        words = unwrap_wrappers(words.get(1..).unwrap_or_default());
    }
    words
}

/// Every command in the script, those inside `$(...)`, loops and subshells too. Text that is only
/// written somewhere (a here-document) holds no command, so a README that names one is not asked about.
fn collect_commands(node: Node<'_>, src: &str, out: &mut Vec<Vec<String>>) {
    if node.kind() == "command" {
        let mut cursor = node.walk();
        let words: Vec<String> = node
            .named_children(&mut cursor)
            .filter(|child| {
                !matches!(
                    child.kind(),
                    "variable_assignment"
                        | "file_redirect"
                        | "herestring_redirect"
                        | "heredoc_redirect"
                        | "comment"
                )
            })
            .filter_map(|child| child.utf8_text(src.as_bytes()).ok())
            .map(unquoted)
            .filter(|word| !word.is_empty())
            .collect();
        if !words.is_empty() {
            out.push(words);
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_commands(child, src, out);
    }
}

/// `"rm"`, `r"m"` and `\rm` are all `rm`. A backslash inside a word stays: it may be a Windows path.
fn unquoted(word: &str) -> String {
    let word: String = word.chars().filter(|c| !matches!(c, '"' | '\'')).collect();
    word.strip_prefix('\\').map(str::to_owned).unwrap_or(word)
}

fn loose_words(cmd: &str) -> Vec<String> {
    cmd.split(|c: char| c.is_whitespace() || ";|&(){}[]<>`$\"',=".contains(c))
        .filter(|word| !word.is_empty())
        .map(unquoted)
        .collect()
}

/// Whether `words` is the command `rule` names. Options may stand in between (`git -C dir push` is
/// `git push`), and an option in the rule may stand anywhere (`find . -name x -delete` is `find -delete`).
fn runs(rule: &[&str], words: &[String]) -> bool {
    let Some((first, rest)) = rule.split_first() else {
        return false;
    };
    let wanted = normalized_command_head(&[(*first).to_owned()]);
    if wanted.is_none() || normalized_command_head(words) != wanted {
        return false;
    }
    let args = words.get(1..).unwrap_or_default();
    let mut at = 0;
    for part in rest {
        if part.starts_with('-') {
            let given = |word: &String| {
                word == part || word.strip_prefix(*part).is_some_and(|r| r.starts_with('='))
            };
            if !args.iter().any(given) {
                return false;
            }
            continue;
        }
        loop {
            let Some(word) = args.get(at) else {
                return false;
            };
            at += 1;
            if word.eq_ignore_ascii_case(part) {
                break;
            }
            if !word.starts_with('-') {
                return false;
            }
            // The option may take a value: one word that is neither an option nor what is looked for.
            if !word.contains('=')
                && args
                    .get(at)
                    .is_some_and(|next| !next.starts_with('-') && !next.eq_ignore_ascii_case(part))
            {
                at += 1;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asks(rule: &str, cmd: &str) -> bool {
        asked_first(cmd, &HashSet::from([rule.to_owned()])).is_some()
    }

    #[test]
    fn a_listed_command_is_found_wherever_it_runs() {
        for cmd in [
            "git push",
            "git push origin main --force",
            "git -C /tmp/site push",
            "git -c user.name=x --no-pager push",
            "cd site && git add . && git push",
            "git commit -m 'done'; git push",
            "GIT_SSH_COMMAND=ssh git push",
            "env A=1 timeout 30 git push",
            "command git push",
            "/usr/bin/git push",
            "echo $(git push 2>&1)",
            "for r in a b; do git push $r; done",
            "if true; then (git push); fi",
            "git push > /tmp/out 2>&1",
            "git push origin \"$(git branch --show-current)\"",
            "sudo git push",
            "bash -c 'cd x && git push'",
            "sh <<'E'\ngit push\nE",
            "git push &",
            "nohup git push",
            "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['git', 'push'])\nPY",
            "git push \"unclosed",
        ] {
            assert!(asks("git push", cmd), "{cmd:?} publishes");
        }
        for cmd in [
            "rm notes.md",
            "rm -rf build",
            "\\rm x",
            "'rm' x",
            "ls | xargs rm",
            "find . -name '*.tmp' -exec rm {} +",
            "RM.EXE x",
            "test -f a && rm a || true",
        ] {
            assert!(asks("rm", cmd), "{cmd:?} deletes");
        }
        assert!(asks("find -delete", "find . -name '*.tmp' -delete"));
        assert!(asks("npm install", "npm --prefix web install left-pad"));
        assert!(asks("Remove-Item", "powershell -Command \"remove-item x\""));
    }

    #[test]
    fn what_only_looks_like_it_is_not_asked_about() {
        for (rule, cmd) in [
            ("git push", "git status"),
            ("git push", "git log --oneline"),
            ("git push", "git stash push"),
            ("git push", "echo 'then git push'"),
            ("git push", "git commit -m 'how to git push'"),
            ("git push", "grep -rn 'git push' docs"),
            ("git push", "cat > README.md <<'E'\nRun git push.\nE"),
            ("rm", "ls rm"),
            ("rm", "npm run rm-old"),
            ("rm", "rmdir empty"),
            ("npm install", "npm run install-check"),
            ("npm install", "npm test"),
            ("find -delete", "find . -name x"),
            ("", "ls"),
            ("   ", "ls"),
        ] {
            assert!(!asks(rule, cmd), "{cmd:?} is not {rule:?}");
        }
        assert_eq!(asked_first("git push", &HashSet::new()), None);
    }

    #[test]
    fn the_one_found_is_named() {
        let rules = HashSet::from(["rm".to_owned(), "git push".to_owned()]);
        assert_eq!(
            asked_first("rm a && git push", &rules).as_deref(),
            Some("git push")
        );
        assert_eq!(asked_first("rm a", &rules).as_deref(), Some("rm"));
    }
}
