//! Cursor-aware Ex paths. Reading, writing and comparisons have different grammars.
use super::{App, ExArgCandidate as Item, ExArgPalette as Palette, Path, PathBuf};
use crate::tui::bed_save;

const DELIMS: &[&str] = &["tab", "comma", "semicolon", "pipe", "space"];

pub(in crate::tui) fn home_suffix(raw: &str) -> Option<&str> {
    match raw {
        "~" => Some(""),
        _ => raw.strip_prefix("~/").map(|rest| rest.trim_start_matches('/')),
    }
}

pub(in crate::tui) fn resolve(raw: &str) -> PathBuf {
    super::resolve_ex_path(raw).unwrap_or_else(|_| raw.into())
}

pub(in crate::tui) fn normalize_filter_paths(input: &str) -> std::borrow::Cow<'_, str> {
    crate::expr::map_external_filter_paths(input, |path| {
        home_suffix(path)?;
        resolve(path).into_os_string().into_string().ok()
    })
}

pub(in crate::tui) fn owns_input(input: &str) -> bool {
    let (_, rest) = super::completion_range_syntax(input.trim_start());
    rest.trim_start()
        .split_once(char::is_whitespace)
        .is_some_and(|(cmd, args)| {
            matches!(
                cmd.trim_end_matches('!'),
                "w" | "write"
                    | "wq"
                    | "x"
                    | "saveas"
                    | "sav"
                    | "mw"
                    | "tomd"
                    | "bed"
                    | "sam"
                    | "vcf"
                    | "Explore" | "Ex" | "explore" | "ex" | "edit" | "e"
                    | "diffsplit"
                    | "vertical"
                    | "vert"
                    | "horizontal"
                    | "hor"
            ) || args.contains('@')
        })
}

pub(in crate::tui) fn read_directory(path: &Path) -> std::io::Result<Vec<String>> {
    let mut items = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let Ok(mut name) = entry.file_name().into_string() else {
            continue;
        };
        if name.chars().any(crate::is_unsafe_terminal_char) {
            continue;
        }
        let kind = entry.file_type()?;
        let kind = if kind.is_symlink() {
            let Ok(metadata) = entry.path().metadata() else {
                continue;
            };
            metadata.file_type()
        } else {
            kind
        };
        if kind.is_dir() {
            name.push('/');
        } else if !kind.is_file() {
            continue;
        }
        items.push(name);
    }
    items.sort_unstable_by(|a, b| {
        b.ends_with('/')
            .cmp(&a.ends_with('/'))
            .then_with(|| a.cmp(b))
    });
    Ok(items)
}

impl App {
    pub(in crate::tui) fn path_matches(&self, prefix: &str) -> Result<Vec<String>, String> {
        if prefix == "~" {
            super::resolve_ex_path(prefix)?;
            return Ok(vec!["~/".into()]);
        }
        let (dir, needle) = prefix.split_at(prefix.rfind('/').map_or(0, |i| i + 1));
        let mut cache = self.ex_live_caches.borrow_mut();
        if cache.fs_dir.as_ref().is_none_or(|(key, _)| key != dir) {
            let raw_dir = if dir.is_empty() { "." } else { dir };
            let entries = super::resolve_ex_path(raw_dir).and_then(|path| {
                read_directory(&path).map_err(|e| format!("{} · {}", e, path.display()))
            });
            cache.fs_dir = Some((dir.into(), entries));
        }
        let entries = cache
            .fs_dir
            .as_ref()
            .unwrap()
            .1
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(entries
            .iter()
            .filter(|s| s.starts_with(needle) && (!s.starts_with('.') || needle.starts_with('.')))
            .map(|s| format!("{dir}{s}"))
            .collect())
    }
}

pub(super) fn hint(title: &str, text: &str) -> Palette {
    Palette {
        title: format!(" {title} "),
        syntax_hint: text.into(),
        candidates: vec![],
        is_fs_path: false,
    }
}

fn options(title: &str, base: &str, query: &str, choices: &[&str], description: &str) -> Palette {
    let mut pal = hint(title, description);
    for &s in choices {
        if s.starts_with(query) && s != query {
            pal.candidates
                .push(Item::new(s, "", description, format!("{base}{s}")));
        }
    }
    pal
}

fn with_tail(mut pal: Palette, tail: &str) -> Palette {
    for item in &mut pal.candidates {
        if item.full_input.ends_with(' ') && tail.starts_with(char::is_whitespace) {
            item.full_input.pop();
            item.cursor_pos -= 1;
        }
        item.full_input.push_str(tail);
    }
    pal
}

fn quote(value: &str, comparison: bool) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    if !value.chars().any(char::is_whitespace) && !value.starts_with(['\'', '"', '-']) {
        return Some(value.to_owned());
    }
    let q = if !comparison || !value.contains('"') {
        '"'
    } else if !value.contains('\'') {
        '\''
    } else {
        return None;
    };
    Some(format!("{q}{value}{q}"))
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Open,
    Compare,
    Genome,
    Export { cmd: &'a str, delimiter: Option<u8> },
    Native(&'a str, bool),
}

impl Target<'_> {
    fn suffixes(self) -> &'static [&'static str] {
        match self {
            Self::Open | Self::Compare | Self::Genome => &[],
            Self::Native("bed", _) => &["bed"],
            Self::Native("sam", _) => &["sam"],
            Self::Native(..) => &["vcf"],
            Self::Export { cmd, .. } if cmd.trim_end_matches('!') == "tomd" => &["md", "txt"],
            Self::Export {
                delimiter: Some(_), ..
            } => &["tsv", "csv", "txt", "tsv.gz", "csv.gz"],
            Self::Export { .. } if !cfg!(feature = "excel") => {
                &["tsv", "csv", "txt", "tsv.gz", "csv.gz", "md"]
            }
            Self::Export { .. } => &["tsv", "csv", "txt", "tsv.gz", "csv.gz", "md", "xlsx"],
        }
    }

    fn description(self, app: &App, path: &str) -> String {
        let file = resolve(path);
        if path.is_empty() {
            return match self {
                Self::Open => "Choose a table, directory or ZIP archive".into(),
                Self::Compare => "Choose one file · --key COLUMN · --columns name|position".into(),
                Self::Genome => "Choose chromosome sizes file".into(),
                Self::Native(ext, _) => format!("Choose a .{ext} output file"),
                Self::Export { cmd, .. } => match cmd.trim_end_matches('!') {
                    "tomd" => "Enter: copy Markdown · or type an output path".into(),
                    "mw" => {
                        let marks = app.bookmark_counts();
                        format!("Write {} visible marked rows{} · choose output", marks.visible, marks.exclusions())
                    }
                    "saveas" | "sav" => "Choose a new default save target".into(),
                    _ => {
                        if let Some(saved) = &app.save_target {
                            format!("Default: {}", saved.display())
                        } else if let Some(source) = bed_save::source_target(app) {
                            format!("Native BED · {} · use .tsv for visible columns", source.display())
                        } else if cmd.ends_with('!') {
                            "Bare ! targets the input if allowed · type a path to export".into()
                        } else {
                            "Choose output · -t tabs · -d separator".into()
                        }
                    }
                },
            };
        }
        if file.is_dir() {
            return "Directory · complete a file inside".into();
        }
        if file.symlink_metadata().is_ok_and(|m| m.is_symlink()) && file.metadata().is_err() {
            return "Symbolic link target unavailable · choose another path".into();
        }
        if !cfg!(feature = "excel")
            && !self.suffixes().is_empty()
            && crate::excel::is_xlsx_path(&file)
        {
            return "Excel export is unavailable in this build".into();
        }
        let (cmd, bang, regular) = match self {
            Self::Open | Self::Compare | Self::Genome => {
                return if file.is_file() {
                    "Existing input file"
                } else {
                    "Choose an existing file"
                }
                .into();
            }
            Self::Native(ext, bang) => {
                if !file
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case(ext))
                {
                    return format!("Expected .{ext} output");
                }
                (format!("{ext} write"), bang, false)
            }
            Self::Export { cmd, delimiter } => {
                let name = cmd.trim_end_matches('!');
                if name == "tomd" && path.to_ascii_lowercase().ends_with(".gz") {
                    return "Markdown does not support gzip".into();
                }
                if delimiter.is_some() && super::write_delimiter(app, &file, delimiter).is_none() {
                    return "Delimiter options require text output".into();
                }
                (name.into(), cmd.ends_with('!'), name != "tomd")
            }
        };
        let native_bed = bed_save::is_bed(&file)
            && app.table.bio_format() == crate::table::BioFormat::Bed
            && !matches!(cmd.as_str(), "mw" | "tomd");
        let policy = if native_bed {
            let kind = if regular { bed_save::Kind::Write } else { bed_save::Kind::Export };
            bed_save::policy(app, &file, bang, kind)
        } else {
            super::check_write_target_policy(app, &file, bang, &cmd, regular, regular)
        };
        if let Err(reason) = policy {
            return reason;
        }
        let action = if file.exists() { "Overwrite" } else { "Create" };
        let note = match cmd.as_str() {
            "wq" | "x" => " and quit if saved",
            "tomd" => " and copy Markdown",
            "saveas" | "sav" => " and set default target",
            _ => "",
        };
        let format = if native_bed { " · native BED fields" } else { "" };
        format!("{action}{note}{format} · {path}")
    }
}

pub(super) fn open(app: &App, base: &str, left: &str, right: &str) -> Palette {
    files(app, base, left, right, "", Target::Open)
}

fn files(app: &App, base: &str, left: &str, right: &str, tail: &str, target: Target) -> Palette {
    let comparison = matches!(target, Target::Compare);
    let first = left.chars().next().filter(|c| matches!(c, '"' | '\''));
    let (left, right) = if let Some(q) = first {
        let inner = &left[1..];
        (
            inner.strip_suffix(q).unwrap_or(inner),
            right.strip_suffix(q).unwrap_or(right),
        )
    } else {
        (left, right)
    };
    let (ending, subpath) = right.split_at(right.find('/').unwrap_or(right.len()));
    let raw = format!("{left}{right}");
    let dir = left.rsplit_once('/').map_or_else(
        || {
            std::env::current_dir()
                .unwrap_or_default()
                .display()
                .to_string()
        },
        |(d, _)| format!("{d}/"),
    );
    let mut title = match target {
        Target::Open => "Open".to_string(),
        Target::Compare => "Compare".to_string(),
        Target::Genome => "Genome".into(),
        Target::Native(ext, _) => format!("Export {ext}"),
        Target::Export { cmd, delimiter } => {
            let mut title = format!("Export Path (:{cmd})");
            let file = resolve(&raw);
            let path = if raw.is_empty() {
                app.save_target.as_deref().unwrap_or(&file)
            } else {
                &file
            };
            if !cmd.starts_with("tomd")
                && let Some(out) = super::write_delimiter(app, path, delimiter)
            {
                let input = app.table.delimiter();
                let label = crate::table::delimiter_label(out);
                if input != out {
                    title.push_str(&format!(
                        " · {} → {label}",
                        crate::table::delimiter_label(input)
                    ))
                } else {
                    title.push_str(&format!(" · Delimiter: {label}"))
                }
            }
            title
        }
    };
    title.push_str(&format!(" · {dir}"));
    let mut pal = hint(&title, &target.description(app, &raw));
    pal.is_fs_path = true;
    if !subpath.is_empty() && left.ends_with('/') {
        pal.syntax_hint = "Move into a path segment to complete it".into();
        return pal;
    }
    let mut names = match app.path_matches(left) {
        Ok(items) => items,
        Err(e) => {
            pal.syntax_hint = e;
            return pal;
        }
    };
    if let Target::Native(ext, _) = target {
        names.retain(|s| {
            s.ends_with('/')
                || Path::new(s)
                    .extension()
                    .is_some_and(|v| v.eq_ignore_ascii_case(ext))
        });
    }
    let existing = names.len();
    let leaf = left.rsplit('/').next().unwrap_or("");
    let suffixes = target.suffixes();
    if right.is_empty() && !leaf.trim_matches('.').is_empty() && !suffixes.is_empty() {
        let split = leaf.rfind('.').filter(|&i| i > 0);
        let mut stem = left;
        if let Some(dot) = split {
            stem = &left[..left.len() - leaf.len() + dot];
            if leaf.ends_with('.') && (stem.ends_with(".tsv") || stem.ends_with(".csv")) {
                stem = &stem[..stem.len() - 4];
            }
        }
        if split.is_some() || names.is_empty() {
            let bed = matches!(target, Target::Export { cmd, delimiter: None }
                if !matches!(cmd.trim_end_matches('!'), "tomd" | "mw"))
                && app.table.bio_format() == crate::table::BioFormat::Bed;
            for ext in bed.then_some("bed").into_iter().chain(suffixes.iter().copied()) {
                let name = format!("{stem}.{ext}");
                if name.starts_with(left) && name != left && !names[..existing].contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    for (i, name) in names.into_iter().enumerate() {
        let directory = name.ends_with('/');
        let matched = name.trim_end_matches('/');
        if !matched.ends_with(ending) || (!subpath.is_empty() && !directory) {
            continue;
        }
        let mut value = if subpath.is_empty() {
            name.clone()
        } else {
            format!("{matched}{subpath}")
        };
        if comparison && value.starts_with('-') {
            value.insert_str(0, "./")
        }
        let Some(mut encoded) = quote(&value, comparison) else {
            continue;
        };
        if directory && subpath.is_empty() && encoded.starts_with(['"', '\'']) {
            encoded.pop();
        }
        if encoded == raw && first.is_none() && subpath.is_empty() && right.is_empty() {
            continue;
        }
        let (badge, detail) = if directory {
            ("dir", "Browse directory")
        } else if i >= existing {
            (
                "ext",
                if name.ends_with(".xlsx") {
                    "Excel · requires ! and Excel support"
                } else {
                    "New file"
                },
            )
        } else if suffixes.is_empty() {
            ("file", "Existing input")
        } else {
            ("exists", "Existing file")
        };
        let mut item = Item::new(
            &name[name[..matched.len()].rfind('/').map_or(0, |i| i + 1)..],
            badge,
            detail,
            format!("{base}{encoded}"),
        );
        if !subpath.is_empty() {
            item.cursor_pos = base.len() + encoded.rfind(subpath).unwrap() + 1
        }
        pal.candidates.push(item);
    }
    if existing == 0 && (raw.is_empty() || raw.ends_with('/')) {
        pal.syntax_hint = if suffixes.is_empty() {
            "No visible files · type . for hidden entries"
        } else {
            "No visible files · type a new filename or . for hidden entries"
        }
        .into();
    } else if pal.candidates.is_empty() && suffixes.is_empty() && !resolve(&raw).is_file() {
        pal.syntax_hint = "No matching file · change the path".into()
    }
    with_tail(pal, tail)
}

fn after_word(tail: &str) -> &str {
    tail.trim_start_matches(|c: char| !c.is_whitespace())
}

pub(super) fn write(app: &App, prefix: &str, cmd: &str, args: &str, tail: &str) -> Palette {
    let (delimiter, path) = if cmd.starts_with("tomd") {
        (None, args)
    } else {
        if let Some((flag, rest)) = args.split_once(char::is_whitespace)
            && matches!(flag, "-d" | "--delimiter")
            && !rest.trim_start().contains(char::is_whitespace)
        {
            let word = rest.trim_start();
            return with_tail(
                options(
                    "Delimiter",
                    &format!("{prefix}{}", &args[..args.len() - word.len()]),
                    word,
                    DELIMS,
                    "Separator · then type a path",
                ),
                after_word(tail),
            );
        }
        if args.starts_with('-') && !args.contains(char::is_whitespace) {
            return with_tail(
                options(
                    "Write options",
                    prefix,
                    args,
                    &["-t ", "-d ", "--tabs ", "--delimiter ", "-- "],
                    "-- before a filename starting with -",
                ),
                after_word(tail),
            );
        }
        match super::split_write_args(args) {
            Ok(parts) => parts,
            Err(e) => return hint("Export Path", &e),
        }
    };
    let base = format!("{prefix}{}", &args[..args.len() - path.len()]);
    files(
        app,
        &base,
        path,
        tail,
        "",
        Target::Export { cmd, delimiter },
    )
}

fn keys(app: &App, base: &str, query: &str) -> Palette {
    let mut p = hint(
        "Comparison key",
        "Unique base column or $position · repeat --key for a composite key",
    );
    let needle = query.trim_start_matches(['\'', '"']);
    let mut counts = std::collections::HashMap::new();
    for i in 0..app.table.base_num_cols() {
        if let Some(s) = app.table.declared_base_column_name(i) {
            *counts.entry(s).or_insert(0) += 1
        }
    }
    for i in 0..app.table.base_num_cols() {
        let col = app.table.declared_base_column_name(i);
        let pos = format!("{}{}", '$', i + 1);
        for k in col
            .filter(|s| counts[s] == 1 && !s.is_empty() && !s.starts_with('$'))
            .into_iter()
            .chain([pos.as_str()])
        {
            if k.starts_with(needle)
                && let Some(value) = quote(k, true)
            {
                p.candidates.push(Item::new(
                    k,
                    "key",
                    col.unwrap_or(""),
                    format!("{base}{value}"),
                ));
            }
        }
    }
    p
}

// Comparison arguments are quoted words, unlike :w which takes the entire remainder.
pub(super) fn diff(app: &App, prefix: &str, cmd: &str, args: &str, tail: &str) -> Palette {
    if app.comparison_member {
        return hint(
            "Compare",
            "Close the current comparison before opening another",
        );
    }
    let mut base = prefix.to_owned();
    let mut rest = args;
    if cmd != "diffsplit" {
        let Some((verb, after)) = args.split_once(char::is_whitespace) else {
            return with_tail(
                options(
                    "Split",
                    prefix,
                    args,
                    &["diffsplit "],
                    "Compare with another file",
                ),
                after_word(tail),
            );
        };
        if verb != "diffsplit" {
            return hint("Split", "Expected diffsplit <file>");
        }
        rest = after.trim_start();
        base.push_str(&args[..args.len() - rest.len()]);
    }
    let full = format!("{rest}{tail}");
    let (words, start, end) = crate::file_diff::ex_cursor_word(&full, rest.len());
    base.push_str(&full[..start]);
    let query = &full[start..rest.len()];
    let suffix = &full[end..];
    let mut pending = None;
    let mut have_path = false;
    let mut positional = false;
    for word in &words {
        if pending.take().is_some() {
            continue;
        }
        match word.as_str() {
            _ if positional => have_path = true,
            "--" => positional = true,
            "--key" | "--columns" | "-d" | "--delimiter" => pending = Some(word.as_str()),
            s if !s.starts_with('-') => have_path = true,
            _ => {}
        }
    }
    let pal = match pending {
        Some("--key") => keys(app, &base, query),
        Some("--columns") => options(
            "Compare columns",
            &base,
            query,
            &["name", "position"],
            "Align by name or position",
        ),
        Some(_) => options("Delimiter", &base, query, DELIMS, "Input delimiter"),
        None if !positional && (query.starts_with('-') || have_path) => options(
            "Compare options",
            &base,
            query,
            &[
                "--key ",
                "--columns ",
                "-d ",
                "--delimiter ",
                "--header",
                "-H",
                "--no-header",
                "--no-quote",
                "-o",
                "-O",
                "-- ",
            ],
            "--key column · --columns name|position · -o stacked · -O vertical",
        ),
        None if have_path => hint("Compare", "Only one comparison path is allowed"),
        None => {
            return files(
                app,
                &base,
                query,
                &full[rest.len()..end],
                suffix,
                Target::Compare,
            );
        }
    };
    with_tail(pal, suffix)
}

pub(super) fn native(app: &App, prefix: &str, cmd: &str, args: &str, tail: &str) -> Palette {
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap();
    let rest = rest.trim_start();
    let base = format!("{prefix}{}", &args[..args.len() - rest.len()]);
    let ext = cmd.trim_end_matches('!');
    if matches!(verb, "write" | "write!") {
        return files(
            app,
            &base,
            rest,
            tail,
            "",
            Target::Native(ext, cmd.ends_with('!') || verb.ends_with('!')),
        );
    }
    if cmd.ends_with('!') {
        return hint(cmd, "Only write accepts !");
    }
    if ext == "bed" && matches!(verb, "check" | "extend") {
        let genome = if verb == "extend" {
            let Some((n, more)) = rest.split_once(char::is_whitespace) else {
                return with_tail(
                    options(
                        "Extend",
                        &base,
                        rest,
                        &["1", "10", "100", "1000"],
                        "Extension in bp · optional --genome FILE",
                    ),
                    after_word(tail),
                );
            };
            if n.parse::<u64>().is_err() {
                return hint("Extend", "Expected a non-negative number of bases");
            }
            more.trim_start()
        } else {
            rest
        };
        let head = format!("{base}{}", &rest[..rest.len() - genome.len()]);
        if let Some(path) = genome
            .strip_prefix("--genome")
            .filter(|s| s.starts_with(char::is_whitespace))
        {
            let path = path.trim_start();
            return files(
                app,
                &format!("{head}{}", &genome[..genome.len() - path.len()]),
                path,
                tail,
                "",
                Target::Genome,
            );
        }
        return with_tail(
            options(
                "BED",
                &head,
                genome,
                &["--genome "],
                "Optional chromosome sizes file",
            ),
            after_word(tail),
        );
    }
    if ext == "sam" && verb == "flag" {
        let last = rest
            .split_ascii_whitespace()
            .next_back()
            .filter(|_| !rest.ends_with(char::is_whitespace))
            .unwrap_or("")
            .trim_start_matches('!');
        let labels: Vec<_> = ["mapped", "primary"]
            .into_iter()
            .chain(crate::sam::FLAGS.iter().map(|bit| bit.name))
            .collect();
        return with_tail(
            options(
                "SAM flag",
                &format!("{base}{}", &rest[..rest.len() - last.len()]),
                last,
                &labels,
                "Prefix ! to negate · separate flags with spaces",
            ),
            after_word(tail),
        );
    }
    hint(
        cmd,
        "Check subcommand and arguments · write FILE for native export",
    )
}

pub(super) fn vim(prefix: &str, args: &str, range: bool) -> Palette {
    let word = args.rsplit(char::is_whitespace).next().unwrap_or("");
    let before = &args[..args.len() - word.len()];
    let mut choices = Vec::new();
    if !range && !before.contains("--") {
        choices.extend(["--view", "--all", "--cell", "--insert"])
    }
    if !before.contains('+') {
        choices.push("+1")
    }
    options(
        "Edit Table in Vim",
        &format!("{prefix}{before}"),
        word,
        &choices,
        if range {
            "Selected cells · optional +LINE"
        } else {
            "--view or --all · optional +LINE · --cell / --insert"
        },
    )
}
