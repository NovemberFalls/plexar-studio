//! A small spec-driven parser reproducing the parts of Python's `argparse` that
//! `studio_cli.py` uses: subcommands, long options (unique-prefix abbreviations,
//! `--opt=value`), flags, positionals (one or `+`), choices, one required
//! mutually exclusive group, `-h/--help`, and argparse's exit-2 error shape.

use std::collections::HashMap;

use crate::help;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    S(String),
    I(i64),
    F(f64),
    B(bool),
    L(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Str,
    Int,
    Float,
    Flag,
    Choice(&'static [&'static str]),
}

struct Opt {
    long: &'static str,
    dest: &'static str,
    kind: Kind,
    default: Option<Val>,
    required: bool,
    /// Mutually exclusive, jointly required group.
    group: bool,
}

struct Pos {
    name: &'static str,
    plus: bool,
    choices: Option<&'static [&'static str]>,
}

struct Spec {
    name: &'static str,
    opts: Vec<Opt>,
    pos: Vec<Pos>,
}

fn opt(long: &'static str, kind: Kind) -> Opt {
    let dest: &'static str = Box::leak(long.replace('-', "_").into_boxed_str());
    Opt { long, dest, kind, default: None, required: false, group: false }
}

fn pos(name: &'static str) -> Pos {
    Pos { name, plus: false, choices: None }
}

fn specs() -> Vec<Spec> {
    let s = |name, opts, pos| Spec { name, opts, pos };
    let timeout = |d: i64| Opt { default: Some(Val::I(d)), ..opt("timeout-ms", Kind::Int) };
    vec![
        s("whoami", vec![], vec![]),
        s("list", vec![], vec![]),
        s("peers", vec![], vec![]),
        s("relay", vec![opt("prefix", Kind::Str), timeout(60_000)], vec![pos("peer"), pos("text")]),
        s(
            "spawn",
            ["name", "harness", "model", "effort", "cwd", "worktree", "orch-run", "orch-node", "brief-sha256", "prompt"].iter().map(|n| opt(n, Kind::Str)).collect(),
            vec![],
        ),
        s("prompt", vec![], vec![pos("worker"), pos("text")]),
        s("send", vec![], vec![pos("worker"), pos("text")]),
        s("run", vec![], vec![pos("worker"), pos("command")]),
        s(
            "wait",
            vec![Opt { default: Some(Val::S("settled".into())), ..opt("until", Kind::Choice(&["settled", "idle", "waiting"])) }, timeout(600_000)],
            vec![pos("worker")],
        ),
        s(
            "wait-output",
            vec![Opt { group: true, ..opt("match", Kind::Str) }, Opt { group: true, ..opt("regex", Kind::Str) }, opt("after", Kind::Int), timeout(600_000)],
            vec![pos("worker")],
        ),
        s("read", vec![Opt { default: Some(Val::I(80)), ..opt("lines", Kind::Int) }, opt("ansi", Kind::Flag)], vec![pos("worker")]),
        s("keys", vec![], vec![pos("worker"), Pos { plus: true, ..pos("keys") }]),
        s("close", vec![], vec![pos("worker")]),
        s("clear", vec![opt("then-prompt", Kind::Str)], vec![pos("worker")]),
        s("adopt", vec![Opt { default: Some(Val::F(600.0)), ..opt("wait-s", Kind::Float) }], vec![pos("peer")]),
        s("self-refresh", vec![Opt { required: true, ..opt("prompt", Kind::Str) }], vec![]),
        s("approval", vec![Opt { default: Some(Val::F(0.0)), ..opt("wait-s", Kind::Float) }], vec![pos("id")]),
        s("events", vec![opt("after", Kind::Int), timeout(60_000), opt("follow", Kind::Flag)], vec![]),
        s(
            "roster",
            vec![Opt { required: true, ..opt("file", Kind::Str) }, opt("only", Kind::Str), opt("adopt", Kind::Flag), opt("dry-run", Kind::Flag)],
            vec![Pos { choices: Some(&["up", "status"]), ..pos("action") }],
        ),
    ]
}

#[derive(Debug)]
pub struct Args {
    pub cmd: String,
    vals: HashMap<&'static str, Val>,
}

impl Args {
    pub fn s(&self, k: &str) -> Option<&str> {
        match self.vals.get(k) {
            Some(Val::S(s)) => Some(s),
            _ => None,
        }
    }
    pub fn i(&self, k: &str) -> Option<i64> {
        match self.vals.get(k) {
            Some(Val::I(i)) => Some(*i),
            _ => None,
        }
    }
    pub fn f(&self, k: &str) -> Option<f64> {
        match self.vals.get(k) {
            Some(Val::F(f)) => Some(*f),
            _ => None,
        }
    }
    pub fn b(&self, k: &str) -> bool {
        matches!(self.vals.get(k), Some(Val::B(true)))
    }
    pub fn l(&self, k: &str) -> Vec<String> {
        match self.vals.get(k) {
            Some(Val::L(l)) => l.clone(),
            _ => Vec::new(),
        }
    }
}

/// A parse that ends the process: `-h` (code 0, stdout) or an error (code 2, stderr).
#[derive(Debug, PartialEq)]
pub struct Exit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn usage_of(help_text: &str) -> String {
    match help_text.find("\n\n") {
        Some(i) => format!("{}\n", &help_text[..i]),
        None => help_text.to_string(),
    }
}

fn error(help_text: &str, prog: &str, msg: &str) -> Exit {
    Exit { code: 2, stdout: String::new(), stderr: format!("{}{prog}: error: {msg}\n", usage_of(help_text)) }
}

fn looks_negative_number(s: &str) -> bool {
    let t = s.strip_prefix('-').unwrap_or("");
    !t.is_empty() && t.parse::<f64>().is_ok()
}

fn is_option_like(s: &str) -> bool {
    s.starts_with('-') && s.len() > 1 && !looks_negative_number(s)
}

fn quoted(items: &[&str]) -> String {
    items.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ")
}

/// The commands `--machine <peer>` can carry to another Studio (O5).
pub const MACHINE_COMMANDS: [&str; 5] = ["spawn", "list", "read", "send", "close"];

/// `--machine <peer>` (or `--machine=<peer>`) before the command, then the command.
pub fn parse(argv: &[String]) -> Result<Args, Exit> {
    let (peer, rest) = match argv.first().map(String::as_str) {
        Some("--machine") => match argv.get(1) {
            Some(p) if !is_option_like(p) => (Some(p.clone()), &argv[2..]),
            _ => return Err(error(help::MAIN, "plexar-studio", "argument --machine: expected one argument")),
        },
        Some(a) if a.starts_with("--machine=") => (Some(a["--machine=".len()..].to_string()), &argv[1..]),
        _ => (None, argv),
    };
    let mut args = parse_command(rest)?;
    if let Some(p) = peer {
        if p.is_empty() {
            return Err(error(help::MAIN, "plexar-studio", "argument --machine: expected one argument"));
        }
        if !MACHINE_COMMANDS.contains(&args.cmd.as_str()) {
            return Err(error(help::MAIN, "plexar-studio", &format!("--machine works with {} only", MACHINE_COMMANDS.join(", "))));
        }
        args.vals.insert("machine", Val::S(p));
    }
    Ok(args)
}

fn parse_command(argv: &[String]) -> Result<Args, Exit> {
    let main_help = help::MAIN;
    let Some(first) = argv.first() else {
        return Err(error(main_help, "plexar-studio", "the following arguments are required: cmd"));
    };
    if first == "-h" || first == "--help" {
        return Err(Exit { code: 0, stdout: main_help.to_string(), stderr: String::new() });
    }
    let table = specs();
    let names: Vec<&str> = table.iter().map(|s| s.name).collect();
    let Some(spec) = table.iter().find(|s| s.name == first) else {
        let msg = if is_option_like(first) {
            "the following arguments are required: cmd".to_string()
        } else {
            format!("argument cmd: invalid choice: '{first}' (choose from {})", quoted(&names))
        };
        return Err(error(main_help, "plexar-studio", &msg));
    };
    let sub_help = help::SUBCOMMANDS.iter().find(|(n, _)| *n == spec.name).map(|(_, h)| *h).unwrap_or("");
    let prog = format!("plexar-studio {}", spec.name);
    let fail = |msg: &str| error(sub_help, &prog, msg);

    let mut vals: HashMap<&'static str, Val> = HashMap::new();
    for o in &spec.opts {
        if let Some(d) = &o.default {
            vals.insert(o.dest, d.clone());
        }
        if o.kind == Kind::Flag {
            vals.insert(o.dest, Val::B(false));
        }
    }
    let mut seen: Vec<&'static str> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut unrecognized: Vec<String> = Vec::new();
    let mut only_pos = false;
    let rest = &argv[1..];
    let mut i = 0;
    while i < rest.len() {
        let tok = &rest[i];
        i += 1;
        if only_pos || !is_option_like(tok) {
            positionals.push(tok.clone());
            continue;
        }
        if tok == "--" {
            only_pos = true;
            continue;
        }
        if tok == "-h" || tok == "--help" {
            return Err(Exit { code: 0, stdout: sub_help.to_string(), stderr: String::new() });
        }
        if !tok.starts_with("--") {
            unrecognized.push(tok.clone());
            continue;
        }
        let (flag, inline) = match tok.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (tok.as_str(), None),
        };
        let wanted = &flag[2..];
        let mut candidates: Vec<&Opt> = spec.opts.iter().filter(|o| o.long == wanted).collect();
        if candidates.is_empty() {
            candidates = spec.opts.iter().filter(|o| o.long.starts_with(wanted)).collect();
            if candidates.is_empty() && "help".starts_with(wanted) && !wanted.is_empty() {
                return Err(Exit { code: 0, stdout: sub_help.to_string(), stderr: String::new() });
            }
        }
        if candidates.len() > 1 {
            let opts: Vec<String> = candidates.iter().map(|o| format!("--{}", o.long)).collect();
            return Err(fail(&format!("ambiguous option: {flag} could match {}", opts.join(", "))));
        }
        let Some(o) = candidates.first().copied() else {
            unrecognized.push(tok.clone());
            continue;
        };
        if o.kind == Kind::Flag {
            if inline.is_some() {
                return Err(fail(&format!("argument --{}: ignored explicit argument '{}'", o.long, inline.unwrap_or_default())));
            }
            vals.insert(o.dest, Val::B(true));
            seen.push(o.long);
            continue;
        }
        let raw = match inline {
            Some(v) => v,
            None => match rest.get(i) {
                Some(next) if !is_option_like(next) => {
                    i += 1;
                    next.clone()
                }
                _ => return Err(fail(&format!("argument --{}: expected one argument", o.long))),
            },
        };
        let v = match o.kind {
            Kind::Str => Val::S(raw),
            Kind::Int => match raw.trim().parse::<i64>() {
                Ok(n) => Val::I(n),
                Err(_) => return Err(fail(&format!("argument --{}: invalid int value: '{raw}'", o.long))),
            },
            Kind::Float => match raw.trim().parse::<f64>() {
                Ok(n) => Val::F(n),
                Err(_) => return Err(fail(&format!("argument --{}: invalid float value: '{raw}'", o.long))),
            },
            Kind::Choice(choices) => {
                if !choices.contains(&raw.as_str()) {
                    return Err(fail(&format!("argument --{}: invalid choice: '{raw}' (choose from {})", o.long, quoted(choices))));
                }
                Val::S(raw)
            }
            Kind::Flag => unreachable!("handled above"),
        };
        // argparse refuses the second member of an exclusive group.
        if o.group {
            if let Some(prev) = spec.opts.iter().find(|p| p.group && p.long != o.long && seen.contains(&p.long)) {
                return Err(fail(&format!("argument --{}: not allowed with argument --{}", o.long, prev.long)));
            }
        }
        vals.insert(o.dest, v);
        seen.push(o.long);
    }

    // Positionals.
    let mut missing: Vec<String> = Vec::new();
    let mut it = positionals.into_iter();
    for p in &spec.pos {
        if p.plus {
            let all: Vec<String> = it.by_ref().collect();
            if all.is_empty() {
                missing.push(p.name.to_string());
            } else {
                vals.insert(p.name, Val::L(all));
            }
        } else {
            match it.next() {
                Some(v) => {
                    if let Some(choices) = p.choices {
                        if !choices.contains(&v.as_str()) {
                            return Err(fail(&format!("argument {}: invalid choice: '{v}' (choose from {})", p.name, quoted(choices))));
                        }
                    }
                    vals.insert(p.name, Val::S(v));
                }
                None => missing.push(p.name.to_string()),
            }
        }
    }
    unrecognized.extend(it);
    for o in spec.opts.iter().filter(|o| o.required && !seen.contains(&o.long)) {
        missing.push(format!("--{}", o.long));
    }
    if spec.opts.iter().any(|o| o.group) && !spec.opts.iter().any(|o| o.group && seen.contains(&o.long)) {
        let names: Vec<String> = spec.opts.iter().filter(|o| o.group).map(|o| format!("--{}", o.long)).collect();
        return Err(fail(&format!("one of the arguments {} is required", names.join(" "))));
    }
    if !missing.is_empty() {
        return Err(fail(&format!("the following arguments are required: {}", missing.join(", "))));
    }
    if !unrecognized.is_empty() {
        return Err(error(main_help, "plexar-studio", &format!("unrecognized arguments: {}", unrecognized.join(" "))));
    }
    Ok(Args { cmd: spec.name.to_string(), vals })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Args, Exit> {
        parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn defaults_and_values() {
        let a = p(&["wait", "w1"]).unwrap();
        assert_eq!((a.s("worker"), a.s("until"), a.i("timeout_ms")), (Some("w1"), Some("settled"), Some(600_000)));
        let a = p(&["wait", "w1", "--until=idle", "--timeout-ms", "5"]).unwrap();
        assert_eq!((a.s("until"), a.i("timeout_ms")), (Some("idle"), Some(5)));
        let a = p(&["read", "w", "--ansi", "--lines", "5"]).unwrap();
        assert!(a.b("ansi"));
        assert_eq!(a.i("lines"), Some(5));
        let a = p(&["keys", "w", "esc", "ctrl+c"]).unwrap();
        assert_eq!(a.l("keys"), ["esc", "ctrl+c"]);
        let a = p(&["adopt", "peer"]).unwrap();
        assert_eq!(a.f("wait_s"), Some(600.0));
        let a = p(&["approval", "x", "--wait-s", "-1"]).unwrap();
        assert_eq!(a.f("wait_s"), Some(-1.0), "a negative number is a value, not an option");
    }

    #[test]
    fn unique_prefix_abbreviations() {
        let a = p(&["wait", "w", "--time", "9"]).unwrap();
        assert_eq!(a.i("timeout_ms"), Some(9));
        let e = p(&["spawn", "--or", "x"]).unwrap_err();
        assert_eq!(e.code, 2);
        assert!(e.stderr.contains("ambiguous option: --or could match --orch-run, --orch-node"), "{}", e.stderr);
    }

    #[test]
    fn exclusive_group_is_required_and_exclusive() {
        let e = p(&["wait-output", "w"]).unwrap_err();
        assert!(e.stderr.ends_with("plexar-studio wait-output: error: one of the arguments --match --regex is required\n"), "{}", e.stderr);
        let e = p(&["wait-output", "w", "--match", "a", "--regex", "b"]).unwrap_err();
        assert!(e.stderr.contains("argument --regex: not allowed with argument --match"));
        assert!(p(&["wait-output", "w", "--regex", "b", "--after", "3"]).is_ok());
    }

    #[test]
    fn errors_use_argparse_shape_and_exit_2() {
        let e = p(&[]).unwrap_err();
        assert_eq!(e.code, 2);
        assert!(e.stderr.starts_with("usage: plexar-studio [-h] [--machine PEER]\n"));
        assert!(e.stderr.ends_with("plexar-studio: error: the following arguments are required: cmd\n"));
        let e = p(&["nope"]).unwrap_err();
        assert!(e.stderr.contains("argument cmd: invalid choice: 'nope' (choose from 'whoami', 'list'"));
        let e = p(&["prompt", "w"]).unwrap_err();
        assert!(e.stderr.contains("plexar-studio prompt: error: the following arguments are required: text"));
        assert!(e.stderr.starts_with("usage: plexar-studio prompt [-h] worker text\n"));
        let e = p(&["wait", "w", "--timeout-ms", "x"]).unwrap_err();
        assert!(e.stderr.contains("argument --timeout-ms: invalid int value: 'x'"));
        let e = p(&["wait", "w", "--until", "never"]).unwrap_err();
        assert!(e.stderr.contains("invalid choice: 'never' (choose from 'settled', 'idle', 'waiting')"));
        let e = p(&["roster", "sideways", "--file", "f"]).unwrap_err();
        assert!(e.stderr.contains("argument action: invalid choice: 'sideways'"));
        let e = p(&["self-refresh"]).unwrap_err();
        assert!(e.stderr.contains("the following arguments are required: --prompt"));
        let e = p(&["whoami", "extra"]).unwrap_err();
        assert!(e.stderr.contains("plexar-studio: error: unrecognized arguments: extra"));
        let e = p(&["spawn", "--name"]).unwrap_err();
        assert!(e.stderr.contains("argument --name: expected one argument"));
    }

    #[test]
    fn help_is_byte_for_byte_the_python_text() {
        let e = p(&["--help"]).unwrap_err();
        assert_eq!((e.code, e.stdout.as_str()), (0, help::MAIN));
        for (name, text) in help::SUBCOMMANDS {
            let e = p(&[name, "-h"]).unwrap_err();
            assert_eq!((e.code, e.stdout.as_str()), (0, *text), "{name}");
        }
        assert_eq!(help::SUBCOMMANDS.len(), 19);
    }
}
