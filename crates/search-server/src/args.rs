//! Command lines of the form `--name value --name value`.

use std::collections::HashMap;

/// The options of a command line; `Err` names what is wrong with it.
pub fn parse(args: impl Iterator<Item = String>) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        let Some(name) = arg.strip_prefix("--") else {
            return Err(format!("unexpected argument {arg:?}"));
        };
        let Some(value) = args.next() else {
            return Err(format!("--{name} needs a value"));
        };
        if out.insert(name.to_string(), value).is_some() {
            return Err(format!("--{name} given twice"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_come_in_pairs() {
        let p = |s: &str| parse(s.split_whitespace().map(str::to_string));
        assert_eq!(p("--a 1 --b-c x").unwrap().len(), 2);
        assert_eq!(p("--a 1").unwrap()["a"], "1");
        assert!(p("").unwrap().is_empty());
        for bad in ["a", "--a", "--a 1 --a 2", "--a 1 b"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
