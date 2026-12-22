//! Tiny env-file parser: `KEY=VALUE` lines, `#` comments, optional
//! `export ` prefix, optional single or double quotes around the value.

use std::collections::HashMap;

use anyhow::{bail, Result};

pub fn parse(content: &str) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (n, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            bail!("env file line {}: expected KEY=VALUE", n + 1);
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("env file line {}: invalid key {k:?}", n + 1);
        }
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        out.insert(k.to_string(), v.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses() {
        let m = super::parse(
            "# comment\nJOB_URL=https://hub.example\nexport A='x y'\nB=\"q=1\"\n\nC=\n",
        )
        .unwrap();
        assert_eq!(m["JOB_URL"], "https://hub.example");
        assert_eq!(m["A"], "x y");
        assert_eq!(m["B"], "q=1");
        assert_eq!(m["C"], "");
        assert!(super::parse("nokey").is_err());
        assert!(super::parse("BAD KEY=1").is_err());
    }
}
