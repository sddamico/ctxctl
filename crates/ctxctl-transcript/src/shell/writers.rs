//! The files that `tee`, `sed -i`, `perl -i`, `cp` and `mv` write, going by their arguments.

use super::Value;

/// The paths that running `name` with `args` writes. None for any other command.
pub(super) fn written_by(name: &str, args: &[Value]) -> Vec<String> {
    match name {
        "tee" => args
            .iter()
            .filter_map(|arg| match arg {
                Value::Known(path) if !path.starts_with('-') => Some(path.clone()),
                Value::Known(_) | Value::Opaque | Value::Several => None,
            })
            .collect(),
        "sed" => edited_in_place(args, &SED),
        "perl" => edited_in_place(args, &PERL),
        "cp" | "mv" => copied_to(args),
        _ => Vec::new(),
    }
}

/// Single-letter options of a command that can edit files in place.
struct InPlaceOptions {
    /// Take the script as their value, so the first plain argument is a file.
    script: &'static str,
    /// Take some other value.
    value: &'static str,
}

const SED: InPlaceOptions = InPlaceOptions {
    script: "ef",
    value: "l",
};
const PERL: InPlaceOptions = InPlaceOptions {
    script: "eE",
    value: "IMmFxCD",
};

/// The files that `sed -i` or `perl -i` edits.
fn edited_in_place(args: &[Value], options: &InPlaceOptions) -> Vec<String> {
    let mut in_place = false;
    let mut has_script = false;
    let mut files = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let option = match arg {
            Value::Known(arg) => arg.strip_prefix('-').filter(|option| !option.is_empty()),
            Value::Opaque => None,
            // It could hold the script, which would make the next argument a file.
            Value::Several if !has_script => return Vec::new(),
            Value::Several => None,
        };
        match option {
            Some(long) if long.starts_with('-') => {
                in_place |= long == "-in-place" || long.starts_with("-in-place=");
                if matches!(long, "-expression" | "-file") {
                    has_script = true;
                    args.next();
                }
                has_script |= long.starts_with("-expression=") || long.starts_with("-file=");
            }
            Some(letters) => {
                let mut letters = letters.chars();
                while let Some(letter) = letters.next() {
                    let takes_script = options.script.contains(letter);
                    has_script |= takes_script;
                    if letter == 'i' {
                        // The rest is the backup suffix.
                        in_place = true;
                        break;
                    }
                    if takes_script || options.value.contains(letter) {
                        if letters.next().is_none() {
                            args.next();
                        }
                        break;
                    }
                }
            }
            None => match arg {
                // BSD sed takes an empty backup suffix as an argument of its own.
                Value::Known(suffix) if suffix.is_empty() => {}
                _ if !has_script => has_script = true,
                Value::Known(file) => files.push(file.clone()),
                Value::Opaque | Value::Several => {}
            },
        }
    }
    if in_place { files } else { Vec::new() }
}

/// The files that `cp` or `mv` writes. Nothing in the text says whether a path is a directory, so
/// only names with an extension count as files.
fn copied_to(args: &[Value]) -> Vec<String> {
    fn file_name(path: &str) -> Option<&str> {
        let name = path.rsplit('/').next()?;
        name.trim_start_matches('.').contains('.').then_some(name)
    }

    let mut paths = Vec::new();
    for arg in args {
        match arg {
            Value::Known(arg) if arg.len() > 1 && arg.starts_with('-') => {
                let long = arg.starts_with("--");
                if long || arg.contains(['r', 'R', 'a', 't']) {
                    return Vec::new();
                }
            }
            Value::Known(path) => paths.push(Some(path.as_str())),
            Value::Opaque => paths.push(None),
            Value::Several => return Vec::new(),
        }
    }
    let Some((Some(target), sources)) = paths.split_last() else {
        return Vec::new();
    };
    let is_directory = target.ends_with('/') || matches!(target.rsplit('/').next(), Some("." | ".."));
    if is_directory || sources.len() > 1 {
        let dir = target.trim_end_matches('/');
        let names = sources.iter().filter_map(|source| file_name((*source)?));
        return names.map(|name| format!("{dir}/{name}")).collect();
    }
    let from_file = matches!(sources, [None]) || matches!(sources, [Some(source)] if file_name(source).is_some());
    if from_file && file_name(target).is_some() {
        vec![(*target).to_string()]
    } else {
        Vec::new()
    }
}
