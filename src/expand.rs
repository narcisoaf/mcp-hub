//! `${VAR}` and `${VAR:-fallback}` in config values (`headers`, `env`): filled in from the
//! hub's own environment each time a server is connected to, so the value itself can stay
//! out of the config file. `$${` is a literal `${`.

/// The parts of a value: literal text and references to variables.
#[derive(Debug, PartialEq)]
enum Part<'a> {
    Text(&'a str),
    Var {
        name: &'a str,
        fallback: Option<&'a str>,
    },
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parts(value: &str) -> Result<Vec<Part<'_>>, String> {
    let mut parts = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        // `$${` is a literal `${`.
        if rest[..start].ends_with('$') {
            parts.push(Part::Text(&rest[..start - 1]));
            parts.push(Part::Text("${"));
            rest = &rest[start + 2..];
            continue;
        }
        if start > 0 {
            parts.push(Part::Text(&rest[..start]));
        }
        let inner = &rest[start + 2..];
        let Some(end) = inner.find('}') else {
            return Err("\"${\" without a closing \"}\"".into());
        };
        let reference = &inner[..end];
        let (name, fallback) = match reference.split_once(":-") {
            Some((name, fallback)) => (name, Some(fallback)),
            None => (reference, None),
        };
        if !valid_name(name) {
            return Err(format!(
                "\"${{{reference}}}\": expected ${{NAME}} or ${{NAME:-fallback}}, NAME being A-Z, a-z, 0-9 and _"
            ));
        }
        parts.push(Part::Var { name, fallback });
        rest = &inner[end + 1..];
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest));
    }
    Ok(parts)
}

/// Whether `value` is well formed. The config is checked with it, so [`expand`] only fails
/// for a variable that is not set.
pub fn check(value: &str) -> Result<(), String> {
    parts(value).map(drop)
}

/// The variables `value` refers to.
pub fn names(value: &str) -> Vec<&str> {
    parts(value)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|part| match part {
            Part::Var { name, .. } => Some(name),
            Part::Text(_) => None,
        })
        .collect()
}

/// `value` with each reference filled in by `lookup`: a variable that is unset (or empty)
/// takes its fallback, and without one is an error naming it.
pub fn expand_with(value: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    for part in parts(value)? {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Var { name, fallback } => {
                match (lookup(name).filter(|v| !v.is_empty()), fallback) {
                    (Some(v), _) => out.push_str(&v),
                    (None, Some(fallback)) => out.push_str(fallback),
                    (None, None) => {
                        return Err(format!("{name} is not set in the hub's environment"));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// [`expand_with`] the hub's environment.
pub fn expand(value: &str) -> Result<String, String> {
    expand_with(value, |name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_in_variables() {
        let env = |name: &str| match name {
            "TOKEN" => Some("abc".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let ok = |v| expand_with(v, env).unwrap();
        assert_eq!(ok("Bearer ${TOKEN}"), "Bearer abc");
        assert_eq!(ok("${TOKEN}${TOKEN}"), "abcabc");
        assert_eq!(ok("${MISSING:-true}"), "true");
        assert_eq!(ok("${EMPTY:-x}"), "x");
        assert_eq!(ok("${MISSING:-}"), "");
        assert_eq!(ok("plain $HOME $ {"), "plain $HOME $ {");
        assert_eq!(ok("$${TOKEN} ${TOKEN}"), "${TOKEN} abc");
        assert!(check("a $${ b").is_ok());
        assert_eq!(
            expand_with("${MISSING}", env).unwrap_err(),
            "MISSING is not set in the hub's environment"
        );
        assert!(check("${OPEN").is_err());
        assert!(check("${1X}").is_err());
        assert!(check("${A B}").is_err());
        assert!(check("${}").is_err());
        assert_eq!(names("a ${X} ${Y:-z}"), ["X", "Y"]);
    }
}
