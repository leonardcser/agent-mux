//! Key sequences and what they do. One table holds the built-in commands and
//! the actions, so the config can bind any of them to more keys or rebind
//! them, and the help screen lists exactly what each view binds.

use std::fmt;

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::actions::{self, Action};
use agent_mux_config::{Builtin, Config, View};

/// One key press. Shift is part of the character, so it is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stroke {
    code: KeyCode,
    ctrl: bool,
    alt: bool,
}

impl Stroke {
    pub const fn key(code: KeyCode) -> Self {
        Self {
            code,
            ctrl: false,
            alt: false,
        }
    }

    pub const fn char(ch: char) -> Self {
        Self::key(KeyCode::Char(ch))
    }

    const fn ctrl(code: KeyCode) -> Self {
        Self {
            code,
            ctrl: true,
            alt: false,
        }
    }

    const fn alt(ch: char) -> Self {
        Self {
            code: KeyCode::Char(ch),
            ctrl: false,
            alt: true,
        }
    }

    /// The digit of a plain digit key, which starts or extends a count.
    pub fn digit(self) -> Option<u32> {
        match self.code {
            KeyCode::Char(ch) if !self.ctrl && !self.alt => ch.to_digit(10),
            _ => None,
        }
    }
}

impl From<KeyEvent> for Stroke {
    fn from(key: KeyEvent) -> Self {
        Self {
            code: key.code,
            ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
            alt: key.modifiers.contains(KeyModifiers::ALT),
        }
    }
}

/// Written as the config writes it: a plain character as itself, any other
/// press in angle brackets, such as `<space>` or `<C-enter>`.
impl fmt::Display for Stroke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let KeyCode::Char(ch) = self.code
            && ch != ' '
            && !self.ctrl
            && !self.alt
        {
            return write!(f, "{ch}");
        }
        f.write_str("<")?;
        if self.ctrl {
            f.write_str("C-")?;
        }
        if self.alt {
            f.write_str("M-")?;
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("space"),
            KeyCode::Char(ch) => write!(f, "{ch}"),
            KeyCode::Enter => f.write_str("enter"),
            KeyCode::Tab => f.write_str("tab"),
            KeyCode::BackTab => f.write_str("S-tab"),
            KeyCode::Esc => f.write_str("esc"),
            KeyCode::Up => f.write_str("up"),
            KeyCode::Down => f.write_str("down"),
            KeyCode::Left => f.write_str("left"),
            KeyCode::Right => f.write_str("right"),
            KeyCode::Backspace => f.write_str("bs"),
            other => write!(f, "{other:?}"),
        }?;
        f.write_str(">")
    }
}

/// The only view a built-in command works in. None: both.
fn only_view(builtin: Builtin) -> Option<View> {
    match builtin {
        Builtin::NextUnread
        | Builtin::PrevUnread
        | Builtin::ToggleRead
        | Builtin::MarkAllRead
        | Builtin::Park
        | Builtin::MoveDown
        | Builtin::MoveUp
        | Builtin::KillAgent => Some(View::Agents),
        Builtin::Remove => Some(View::Projects),
        _ => None,
    }
}

fn help(builtin: Builtin, view: View) -> &'static str {
    match (builtin, view) {
        (Builtin::SwitchView, _) => "switch Agents / Projects",
        (Builtin::Down, _) => "move down",
        (Builtin::Up, _) => "move up",
        (Builtin::First, _) => "go to first",
        (Builtin::Last, _) => "go to last",
        (Builtin::HalfPageDown, _) => "move down half a page",
        (Builtin::HalfPageUp, _) => "move up half a page",
        (Builtin::PrevProject, _) => "previous project",
        (Builtin::NextProject, _) => "next project",
        (Builtin::NextUnread, _) => "next unread, else waiting/working agent in group",
        (Builtin::PrevUnread, _) => "previous unread, else waiting/working agent in group",
        (Builtin::CollapseSection, _) => "collapse section",
        (Builtin::Visual, _) => "select a range of rows",
        (Builtin::MoveDown, _) => "move agent down in its session",
        (Builtin::MoveUp, _) => "move agent up in its session",
        (Builtin::Open, View::Agents) => "open agent",
        (Builtin::Open, View::Projects) => "open its most urgent agent, else its session",
        (Builtin::ToggleRead, _) => "toggle read/unread",
        (Builtin::MarkAllRead, _) => "mark all read",
        (Builtin::Stash, View::Agents) => "stash/unstash agent",
        (Builtin::Stash, View::Projects) => "stash/unstash checkout agents",
        (Builtin::Unstash, View::Agents) => "unstash agent",
        (Builtin::Unstash, View::Projects) => "unstash checkout agents",
        (Builtin::Park, _) => "park/unpark until it needs you",
        (Builtin::Undo, _) => "undo stash, park or read change",
        (Builtin::Redo, _) => "redo stash, park or read change",
        (Builtin::KillAgent, _) => "kill agent, or forget dormant workspace",
        (Builtin::Remove, _) => "delete worktree, or forget project or workspace",
        (Builtin::Find, _) => "find an agent, project or directory",
        (Builtin::Narrow, _) => "narrow sidebar",
        (Builtin::Widen, _) => "widen sidebar",
        (Builtin::Help, _) => "toggle help",
        (Builtin::Quit, _) => "quit",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Builtin(Builtin),
    Action(Action),
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub keys: Vec<Stroke>,
    /// The only view the binding applies to. None: both.
    view: Option<View>,
    pub command: Command,
}

impl Binding {
    fn applies_to(&self, view: View) -> bool {
        self.view.is_none_or(|own| own == view)
    }

    fn overlaps(&self, other: &Binding) -> bool {
        self.view.is_none() || other.view.is_none() || self.view == other.view
    }

    pub fn label(&self) -> String {
        self.keys.iter().map(Stroke::to_string).collect()
    }
}

/// What a sequence of key presses means so far.
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    Run(&'a Command),
    /// The presses start a longer binding.
    Pending,
    Unbound,
}

#[derive(Clone, Debug, Default)]
pub struct Keymap {
    bindings: Vec<Binding>,
}

impl Keymap {
    /// The built-in bindings and default actions, with the configured ones
    /// replacing, in the views they apply to, any default on the same keys or
    /// on keys they start with: configuring `<space>gd` unbinds the default
    /// `<space>`, so space can lead sequences.
    pub fn new(config: &Config) -> Result<Self> {
        let mut bindings = builtins();
        for (spec, action) in actions::defaults() {
            bindings.push(Binding {
                keys: parse_keys(spec)?,
                view: action.view.only(),
                command: Command::Action(actions::parse(&action)?),
            });
        }
        let mut configured: Vec<(String, Binding)> = Vec::new();
        for (spec, builtin) in &config.keys {
            let binding = Binding {
                keys: parse_keys(spec).with_context(|| format!("keys.{spec}"))?,
                view: only_view(*builtin),
                command: Command::Builtin(*builtin),
            };
            configured.push((format!("keys.{spec}"), binding));
        }
        for (spec, action) in &config.actions {
            let binding = Binding {
                keys: parse_keys(spec).with_context(|| format!("actions.{spec}"))?,
                view: action.view.only(),
                command: Command::Action(
                    actions::parse(action).with_context(|| format!("actions.{spec}"))?,
                ),
            };
            configured.push((format!("actions.{spec}"), binding));
        }
        for (i, (name, binding)) in configured.iter().enumerate() {
            if configured[..i]
                .iter()
                .any(|(_, other)| other.keys == binding.keys && other.overlaps(binding))
            {
                bail!("{name}: keys are bound twice");
            }
        }
        let configured: Vec<Binding> = configured.into_iter().map(|(_, b)| b).collect();
        for binding in &configured {
            bindings.retain_mut(|default| {
                if !binding.keys.starts_with(&default.keys) || !default.overlaps(binding) {
                    return true;
                }
                // A binding for one view keeps the default in the other.
                match (default.view, binding.view) {
                    (None, Some(view)) => {
                        default.view = Some(view.other());
                        true
                    }
                    _ => false,
                }
            });
        }
        bindings.extend(configured);
        // Without timeouts, a binding that starts a longer one could never run.
        for binding in &bindings {
            if let Some(longer) = bindings.iter().find(|other| {
                binding.overlaps(other)
                    && other.keys.len() > binding.keys.len()
                    && other.keys.starts_with(&binding.keys)
            }) {
                bail!(
                    "keys {} cannot be bound: they start {}",
                    binding.label(),
                    longer.label()
                );
            }
        }
        Ok(Self { bindings })
    }

    pub fn lookup(&self, keys: &[Stroke], view: View) -> Lookup<'_> {
        let mut pending = false;
        for binding in self.bindings.iter().filter(|b| b.applies_to(view)) {
            if binding.keys == keys {
                return Lookup::Run(&binding.command);
            }
            pending |= binding.keys.starts_with(keys);
        }
        if pending {
            Lookup::Pending
        } else {
            Lookup::Unbound
        }
    }

    /// The bindings of `view` in table order.
    pub fn bindings(&self, view: View) -> impl Iterator<Item = &Binding> {
        self.bindings.iter().filter(move |b| b.applies_to(view))
    }

    /// The bindings of `view` that `keys` start, as the keys still to press
    /// and what they do, in key order with each lowercase key before its
    /// shifted one.
    pub fn continuations(&self, keys: &[Stroke], view: View) -> Vec<(String, String)> {
        let mut next: Vec<(String, String)> = self
            .bindings(view)
            .filter(|binding| binding.keys.len() > keys.len() && binding.keys.starts_with(keys))
            .map(|binding| {
                let rest = binding.keys[keys.len()..]
                    .iter()
                    .map(Stroke::to_string)
                    .collect();
                let text = match &binding.command {
                    Command::Builtin(builtin) => help(*builtin, view).to_string(),
                    Command::Action(action) => action.description.clone(),
                };
                (rest, text)
            })
            .collect();
        next.sort_by_key(|(rest, _)| (rest.to_lowercase(), rest.chars().any(char::is_uppercase)));
        next
    }

    /// Built-in commands of `view` with all their keys, for the help screen.
    pub fn builtin_help(
        &self,
        view: View,
        keep: impl Fn(&Binding) -> bool,
    ) -> Vec<(String, &'static str)> {
        let mut rows: Vec<(Builtin, Vec<String>)> = Vec::new();
        for binding in self.bindings(view).filter(|binding| keep(binding)) {
            let Command::Builtin(builtin) = binding.command else {
                continue;
            };
            match rows.iter_mut().find(|(other, _)| *other == builtin) {
                Some((_, labels)) => labels.push(binding.label()),
                None => rows.push((builtin, vec![binding.label()])),
            }
        }
        rows.into_iter()
            .map(|(builtin, labels)| (labels.join("/"), help(builtin, view)))
            .collect()
    }
}

/// Parses a configured key sequence. Each character is one press, such as
/// `dd` or `gp`; `ctrl-x` or `C-x` adds Ctrl to the character after it. Keys
/// without a character go in angle brackets, with optional `C-` and `M-`:
/// `<enter>`, `<C-enter>`, `<space>`, `<tab>`, `<esc>`, `<up>`, `<M-x>`.
fn parse_keys(spec: &str) -> Result<Vec<Stroke>> {
    let mut keys = Vec::new();
    let mut rest = spec;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('<')
            && let Some(end) = closing_bracket(after)
        {
            keys.push(parse_named(&after[..end])?);
            rest = &after[end + 1..];
            continue;
        }
        let (ctrl, after) = match rest
            .strip_prefix("ctrl-")
            .or_else(|| rest.strip_prefix("C-"))
        {
            Some(after) if !after.is_empty() => (true, after),
            _ => (false, rest),
        };
        let mut chars = after.chars();
        let ch = chars.next().unwrap_or_default();
        if ch.is_control() {
            bail!("keys may not contain control characters");
        }
        keys.push(if ctrl {
            Stroke::ctrl(KeyCode::Char(ch))
        } else {
            Stroke::char(ch)
        });
        rest = chars.as_str();
    }
    match keys.first() {
        None => bail!("keys are empty"),
        Some(first) if first.digit().is_some() => {
            bail!("keys may not start with a digit, which starts a count")
        }
        _ => Ok(keys),
    }
}

/// Where the `>` that closes a bracketed press is, in the text after `<`.
/// The key after the modifiers may itself be `>`, as in `<M->>`.
fn closing_bracket(after: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(modifier) = ["C-", "M-"]
        .into_iter()
        .find(|modifier| after[start..].starts_with(modifier))
    {
        start += modifier.len();
    }
    let first = after[start..].chars().next()?;
    start += first.len_utf8();
    after[start..].find('>').map(|end| start + end)
}

/// One press written in angle brackets, without them.
fn parse_named(name: &str) -> Result<Stroke> {
    let mut stroke = Stroke::key(KeyCode::Null);
    let mut rest = name;
    loop {
        if let Some(after) = rest.strip_prefix("C-") {
            stroke.ctrl = true;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("M-") {
            stroke.alt = true;
            rest = after;
        } else {
            break;
        }
    }
    let mut chars = rest.chars();
    stroke.code = match (chars.next(), chars.next()) {
        (Some(ch), None) if !ch.is_control() => KeyCode::Char(ch),
        _ => match rest.to_ascii_lowercase().as_str() {
            "enter" | "cr" => KeyCode::Enter,
            "space" => KeyCode::Char(' '),
            "tab" => KeyCode::Tab,
            "s-tab" => KeyCode::BackTab,
            "esc" => KeyCode::Esc,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "bs" | "backspace" => KeyCode::Backspace,
            _ => bail!("unknown key <{name}>"),
        },
    };
    Ok(stroke)
}

/// The default keys. Built-ins without one here, such as `unstash`, can be
/// bound in the config.
fn builtins() -> Vec<Binding> {
    use Builtin::*;
    use KeyCode::{BackTab, Down as DownKey, Enter, Esc, Left, Tab, Up as UpKey};
    let char = Stroke::char;
    let key = Stroke::key;
    let table: Vec<(Vec<Stroke>, Builtin)> = vec![
        (vec![key(Tab)], SwitchView),
        (vec![key(BackTab)], SwitchView),
        (vec![char('j')], Down),
        (vec![key(DownKey)], Down),
        (vec![Stroke::ctrl(KeyCode::Char('n'))], Down),
        (vec![char('k')], Up),
        (vec![key(UpKey)], Up),
        (vec![Stroke::ctrl(KeyCode::Char('p'))], Up),
        (vec![char('g'), char('g')], First),
        (vec![Stroke::alt('<')], First),
        (vec![char('G')], Last),
        (vec![Stroke::alt('>')], Last),
        (vec![Stroke::ctrl(KeyCode::Char('d'))], HalfPageDown),
        (vec![Stroke::ctrl(KeyCode::Char('u'))], HalfPageUp),
        (vec![char('{')], PrevProject),
        (vec![char('}')], NextProject),
        (vec![char('n')], NextUnread),
        (vec![char('N')], PrevUnread),
        (vec![char('h')], CollapseSection),
        (vec![key(Left)], CollapseSection),
        (vec![char('v')], Visual),
        (vec![char('V')], Visual),
        (vec![char('J')], MoveDown),
        (vec![char('K')], MoveUp),
        (vec![key(Enter)], Open),
        (vec![char(' ')], ToggleRead),
        (vec![char('R')], MarkAllRead),
        (vec![char('s')], Stash),
        (vec![char('w')], Park),
        (vec![char('u')], Undo),
        (vec![Stroke::ctrl(KeyCode::Char('z'))], Undo),
        (vec![Stroke::ctrl(KeyCode::Char('r'))], Redo),
        (vec![char('d'), char('d')], KillAgent),
        (vec![char('d'), char('d')], Remove),
        (vec![char('/')], Find),
        (vec![char('H')], Narrow),
        (vec![char('L')], Widen),
        (vec![char('?')], Help),
        (vec![char('q')], Quit),
        (vec![key(Esc)], Quit),
    ];
    table
        .into_iter()
        .map(|(keys, builtin)| Binding {
            keys,
            view: only_view(builtin),
            command: Command::Builtin(builtin),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use agent_mux_config::{ActionConfig, ActionMode, ActionView};

    fn config(actions: Vec<(&str, ActionConfig)>) -> Config {
        Config {
            actions: actions
                .into_iter()
                .map(|(spec, action)| (spec.to_string(), action))
                .collect::<BTreeMap<_, _>>(),
            ..Config::default()
        }
    }

    fn command(cmd: &str, view: Option<View>) -> ActionConfig {
        ActionConfig {
            cmd: cmd.to_string(),
            view: match view {
                None => ActionView::Both,
                Some(View::Agents) => ActionView::Agents,
                Some(View::Projects) => ActionView::Projects,
            },
            ..ActionConfig::default()
        }
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> Stroke {
        Stroke::from(KeyEvent::new(code, modifiers))
    }

    fn run<'a>(keymap: &'a Keymap, keys: &[Stroke], view: View) -> Option<&'a Command> {
        match keymap.lookup(keys, view) {
            Lookup::Run(command) => Some(command),
            _ => None,
        }
    }

    fn cmd(command: Option<&Command>) -> Option<&str> {
        match command {
            Some(Command::Action(action)) => Some(&action.cmd),
            _ => None,
        }
    }

    #[test]
    fn strokes_match_plain_shifted_control_and_alt_presses() {
        let keymap = Keymap::new(&config(vec![
            ("x", command("a", None)),
            ("P", command("b", None)),
            ("ctrl-x", command("c", None)),
        ]))
        .unwrap();
        let find = |stroke| cmd(run(&keymap, &[stroke], View::Agents));
        assert_eq!(
            find(press(KeyCode::Char('x'), KeyModifiers::NONE)),
            Some("a")
        );
        assert_eq!(
            find(press(KeyCode::Char('P'), KeyModifiers::SHIFT)),
            Some("b")
        );
        assert_eq!(
            find(press(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            Some("c")
        );
        assert_eq!(find(press(KeyCode::Char('x'), KeyModifiers::ALT)), None);
        assert_eq!(find(press(KeyCode::Char('z'), KeyModifiers::NONE)), None);
    }

    #[test]
    fn sequences_wait_for_their_last_key() {
        let keymap = Keymap::new(&config(vec![("gp", command("git push", None))])).unwrap();
        let g = Stroke::char('g');
        assert_eq!(keymap.lookup(&[g], View::Agents), Lookup::Pending);
        assert_eq!(
            keymap.lookup(&[g, g], View::Agents),
            Lookup::Run(&Command::Builtin(Builtin::First))
        );
        assert_eq!(
            cmd(run(&keymap, &[g, Stroke::char('p')], View::Projects)),
            Some("git push")
        );
        assert_eq!(
            keymap.lookup(&[g, Stroke::char('x')], View::Agents),
            Lookup::Unbound
        );
    }

    #[test]
    fn dd_is_scoped_by_view_and_rebinds_per_view() {
        let dd = [Stroke::char('d'), Stroke::char('d')];
        let defaults = Keymap::new(&Config::default()).unwrap();
        assert_eq!(
            run(&defaults, &dd, View::Agents),
            Some(&Command::Builtin(Builtin::KillAgent))
        );
        assert_eq!(
            run(&defaults, &dd, View::Projects),
            Some(&Command::Builtin(Builtin::Remove))
        );
        let delete = config(vec![("dd", command("remove", Some(View::Projects)))]);
        let keymap = Keymap::new(&delete).unwrap();
        assert_eq!(
            run(&keymap, &dd, View::Agents),
            Some(&Command::Builtin(Builtin::KillAgent))
        );
        assert_eq!(cmd(run(&keymap, &dd, View::Projects)), Some("remove"));
        let both = Keymap::new(&config(vec![("dd", command("remove", None))])).unwrap();
        assert_eq!(cmd(run(&both, &dd, View::Agents)), Some("remove"));
        assert_eq!(cmd(run(&both, &dd, View::Projects)), Some("remove"));
    }

    #[test]
    fn configured_keys_replace_defaults_and_split_shared_ones() {
        let a = [Stroke::char('a')];
        let keymap = Keymap::new(&config(vec![(
            "a",
            command("lazygit", Some(View::Projects)),
        )]))
        .unwrap();
        assert_eq!(cmd(run(&keymap, &a, View::Projects)), Some("lazygit"));
        assert!(matches!(
            run(&keymap, &a, View::Agents),
            Some(Command::Action(action)) if action.mode == ActionMode::Agent
        ));
        let j = Keymap::new(&config(vec![("j", command("jump", None))])).unwrap();
        assert_eq!(
            cmd(run(&j, &[Stroke::char('j')], View::Agents)),
            Some("jump")
        );
        assert_eq!(
            run(&j, &[Stroke::key(KeyCode::Down)], View::Agents),
            Some(&Command::Builtin(Builtin::Down))
        );
    }

    #[test]
    fn configured_sequences_replace_defaults_they_start_with() {
        let space = Stroke::char(' ');
        let gd = [space, Stroke::char('g'), Stroke::char('d')];
        let agents = Keymap::new(&config(vec![(
            "<space>gd",
            command("smelt diff", Some(View::Agents)),
        )]))
        .unwrap();
        assert_eq!(agents.lookup(&[space], View::Agents), Lookup::Pending);
        assert_eq!(cmd(run(&agents, &gd, View::Agents)), Some("smelt diff"));
        let projects = Keymap::new(&config(vec![(
            "<space>gd",
            command("smelt diff", Some(View::Projects)),
        )]))
        .unwrap();
        assert_eq!(
            run(&projects, &[space], View::Agents),
            Some(&Command::Builtin(Builtin::ToggleRead))
        );
    }

    #[test]
    fn ambiguous_or_invalid_keys_are_rejected() {
        for entries in [
            vec![("g", command("cmd", None))],
            vec![("d", command("cmd", Some(View::Agents)))],
            vec![("x", command("a", None)), ("xy", command("b", None))],
            vec![("ctrl-x", command("a", None)), ("C-x", command("b", None))],
            vec![("1", command("cmd", None))],
            vec![("", command("cmd", None))],
            vec![("\t", command("cmd", None))],
            vec![("x", command("  ", None))],
        ] {
            assert!(
                Keymap::new(&config(entries.clone())).is_err(),
                "{entries:?}"
            );
        }
        let split = vec![
            ("x", command("a", Some(View::Agents))),
            ("xy", command("b", Some(View::Projects))),
        ];
        assert!(Keymap::new(&config(split)).is_ok());
    }

    #[test]
    fn configured_builtins_get_keys_in_their_own_view() {
        let config: Config = toml::from_str(
            "[keys]\n\"<C-enter>\" = \"park\"\nu = \"unstash\"\n\"<M-x>\" = \"mark-all-read\"\n",
        )
        .unwrap();
        let keymap = Keymap::new(&config).unwrap();
        let ctrl_enter = press(KeyCode::Enter, KeyModifiers::CONTROL);
        let builtin = |keys: &[Stroke], view| match keymap.lookup(keys, view) {
            Lookup::Run(Command::Builtin(builtin)) => Some(*builtin),
            _ => None,
        };
        assert_eq!(builtin(&[ctrl_enter], View::Agents), Some(Builtin::Park));
        assert_eq!(builtin(&[ctrl_enter], View::Projects), None);
        assert_eq!(
            builtin(&[Stroke::char('w')], View::Agents),
            Some(Builtin::Park)
        );
        let u = [Stroke::char('u')];
        assert_eq!(builtin(&u, View::Projects), Some(Builtin::Unstash));
        assert_eq!(
            builtin(
                &[press(KeyCode::Char('x'), KeyModifiers::ALT)],
                View::Agents
            ),
            Some(Builtin::MarkAllRead)
        );
        for source in [
            "[keys]\n\"<C-nope>\" = \"park\"",
            "[keys]\nx = \"park\"\n[actions.x]\ncmd = \"ls\"\nview = \"agents\"",
        ] {
            let config: Config = toml::from_str(source).unwrap();
            assert!(Keymap::new(&config).is_err(), "{source}");
        }
        assert!(toml::from_str::<Config>("[keys]\nx = \"fly\"").is_err());
    }

    #[test]
    fn actions_default_to_both_views() {
        let config: Config = toml::from_str(
            "[actions.x]\ncmd = \"ls\"\n[actions.z]\ncmd = \"ls\"\nview = \"projects\"",
        )
        .unwrap();
        let keymap = Keymap::new(&config).unwrap();
        let (x, z) = ([Stroke::char('x')], [Stroke::char('z')]);
        for view in [View::Agents, View::Projects] {
            assert!(matches!(
                keymap.lookup(&x, view),
                Lookup::Run(Command::Action(_))
            ));
        }
        assert_eq!(keymap.lookup(&z, View::Agents), Lookup::Unbound);
    }

    #[test]
    fn defaults_bind_one_key_per_verb() {
        let keymap = Keymap::new(&Config::default()).unwrap();
        for stroke in [
            press(KeyCode::Enter, KeyModifiers::CONTROL),
            Stroke::char('o'),
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            for view in [View::Agents, View::Projects] {
                assert_eq!(keymap.lookup(&[stroke], view), Lookup::Unbound, "{stroke}");
            }
        }
        assert_eq!(
            keymap.lookup(&[Stroke::char('n')], View::Agents),
            Lookup::Run(&Command::Builtin(Builtin::NextUnread))
        );
        assert_eq!(
            keymap.lookup(&[Stroke::char('R')], View::Agents),
            Lookup::Run(&Command::Builtin(Builtin::MarkAllRead))
        );
        assert_eq!(
            keymap.lookup(&[Stroke::char('N')], View::Agents),
            Lookup::Run(&Command::Builtin(Builtin::PrevUnread))
        );
    }

    #[test]
    fn labels_are_written_as_the_config_writes_keys() {
        for spec in [
            "gd",
            "<space>gd",
            "<C-enter>",
            "<C-n>",
            "<M-<>",
            "<M->>",
            "<S-tab>",
            "<bs>",
        ] {
            let keys = parse_keys(spec).unwrap();
            let label: String = keys.iter().map(Stroke::to_string).collect();
            assert_eq!(label, spec);
            assert_eq!(parse_keys(&label).unwrap(), keys);
        }
    }

    #[test]
    fn help_lists_each_builtin_once_with_all_its_keys() {
        let keymap = Keymap::new(&Config::default()).unwrap();
        let agents = keymap.builtin_help(View::Agents, |_| true);
        assert!(agents.contains(&("j/<down>/<C-n>".to_string(), "move down")));
        assert!(agents.contains(&("dd".to_string(), "kill agent, or forget dormant workspace")));
        assert!(
            !agents
                .iter()
                .any(|(_, help)| *help == "delete worktree, or forget project or workspace")
        );
        let projects = keymap.builtin_help(View::Projects, |_| true);
        assert!(projects.contains(&(
            "dd".to_string(),
            "delete worktree, or forget project or workspace"
        )));
        assert!(
            !projects
                .iter()
                .any(|(_, help)| *help == "toggle read/unread")
        );
    }
}
