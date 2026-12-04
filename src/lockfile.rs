//! Reading a `Cargo.lock`.
//!
//! A lockfile is TOML, but only the small part of TOML that Cargo writes: a
//! few lines of comment, `version = 4` at the top, and one `[[package]]` table
//! per package with `name`, `version`, `source` and `checksum` as quoted
//! strings and `dependencies` as an array over several lines. This reads
//! exactly that, by hand, rather than pulling a TOML parser and serde into
//! every application for three keys of one file. The format has been the same
//! since lockfile version 3 (Rust 1.53), and versions 1 and 2 only differ in
//! what this reader skips anyway: the `[metadata]` table of checksums, and how
//! dependencies are written.
//!
//! Anything it does not understand, it skips. A package without a name or a
//! version is left out rather than guessed at. It never panics.

/// One package the lockfile pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    /// Where Cargo got it, as Cargo writes it: `registry+https://…` for
    /// crates.io and other registries, `sparse+https://…` for a sparse
    /// registry, `git+https://…?branch=main#commit` for git. `None` for the
    /// application's own crates and any other crate read from a path.
    pub source: Option<String>,
}

/// What a lockfile says.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Lockfile {
    /// The format's version, from `version = 4` at the top. Versions 1 and 2
    /// do not write one.
    pub version: Option<u32>,
    /// Every package, in the order the lockfile lists them, which is by name
    /// and then by version.
    pub packages: Vec<Package>,
}

/// Reads the packages out of a lockfile's text.
pub(crate) fn read(text: &str) -> Lockfile {
    let mut lockfile = Lockfile::default();
    // The package whose table is being read, if a `[[package]]` table is.
    let mut current: Option<PartialPackage> = None;
    // Whether the reader is before the first table, where `version` is the
    // format's version rather than a package's.
    let mut at_the_top = true;

    for line in text.lines() {
        let line = line.trim();

        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // A table header ends the table before it.
        if line.starts_with('[') {
            if let Some(package) = current.take().and_then(PartialPackage::finish) {
                lockfile.packages.push(package);
            }

            at_the_top = false;

            // `[[patch.unused]]` lists patches that are not used, so those
            // packages are not in the application. `[metadata]` holds the
            // checksums of format 1. Neither is a package.
            if line == "[[package]]" {
                current = Some(PartialPackage::default());
            }

            continue;
        }

        // The lines of a `dependencies` array, and anything else that is not
        // `key = value`, are skipped.
        let Some((key, value)) = key_and_value(line) else {
            continue;
        };

        if at_the_top {
            if key == "version" {
                lockfile.version = value.parse().ok();
            }
            continue;
        }

        let Some(package) = current.as_mut() else {
            continue;
        };

        let field = match key {
            "name" => &mut package.name,
            "version" => &mut package.version,
            "source" => &mut package.source,
            _ => continue,
        };

        *field = string_value(value);
    }

    if let Some(package) = current.take().and_then(PartialPackage::finish) {
        lockfile.packages.push(package);
    }

    lockfile
}

/// A package whose table is still being read.
#[derive(Default)]
struct PartialPackage {
    name: Option<String>,
    version: Option<String>,
    source: Option<String>,
}

impl PartialPackage {
    fn finish(self) -> Option<Package> {
        let name = self.name.filter(|name| !name.is_empty())?;
        let version = self.version.filter(|version| !version.is_empty())?;

        Some(Package {
            name,
            version,
            source: self.source.filter(|source| !source.is_empty()),
        })
    }
}

/// Splits `key = value` into its two sides, when the key is a bare TOML key.
/// A line of an array such as ` "serde 1.0.219",` has no such key.
fn key_and_value(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    let key = key.trim();

    let is_bare_key = !key.is_empty()
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        });

    is_bare_key.then(|| (key, value.trim()))
}

/// The text of a TOML string: `"basic"`, with its escapes, or `'literal'`.
/// What follows the closing quote is a comment at most, and is ignored.
/// `None` for anything else, such as a number or the start of an array.
fn string_value(value: &str) -> Option<String> {
    if let Some(literal) = value.strip_prefix('\'') {
        return literal.split_once('\'').map(|(text, _)| text.to_string());
    }

    let mut characters = value.strip_prefix('"')?.chars();
    let mut text = String::new();

    loop {
        match characters.next()? {
            '"' => return Some(text),
            '\\' => match characters.next()? {
                'n' => text.push('\n'),
                't' => text.push('\t'),
                'r' => text.push('\r'),
                'b' => text.push('\u{8}'),
                'f' => text.push('\u{c}'),
                'u' => text.push(unicode_escape(&mut characters, 4)?),
                'U' => text.push(unicode_escape(&mut characters, 8)?),
                other => text.push(other),
            },
            other => text.push(other),
        }
    }
}

/// The character of a `\u` or `\U` escape, from its hex digits.
fn unicode_escape(characters: &mut std::str::Chars<'_>, digits: usize) -> Option<char> {
    let hex: String = characters.by_ref().take(digits).collect();

    if hex.len() != digits {
        return None;
    }

    char::from_u32(u32::from_str_radix(&hex, 16).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn package(name: &str, version: &str, source: Option<&str>) -> Package {
        Package {
            name: name.to_string(),
            version: version.to_string(),
            source: source.map(str::to_string),
        }
    }

    /// Written by Cargo 1.100 for a workspace of two crates, `app` and
    /// `shared`, where `app` depends on `itoa` at two versions from crates.io
    /// and on a third from git, and `shared` depends on `memchr`.
    #[test]
    fn reads_a_workspace_in_format_4() {
        let lockfile = read(include_str!("../tests/lockfiles/workspace-v4.lock"));

        assert_eq!(lockfile.version, Some(4));
        assert_eq!(
            lockfile.packages,
            vec![
                package("app", "0.1.0", None),
                package("itoa", "0.4.8", Some(CRATES_IO)),
                package(
                    "itoa",
                    "1.0.15",
                    Some(
                        "git+https://github.com/dtolnay/itoa?tag=1.0.15#e2766b868e4ac1ae2bf5bea1ac43d4c0da23b899"
                    )
                ),
                package("itoa", "1.0.19", Some(CRATES_IO)),
                package("memchr", "2.8.3", Some(CRATES_IO)),
                package("shared", "0.1.0", None),
            ]
        );
    }

    /// Written by Cargo 1.100 for a crate whose `rust-version` is older than
    /// format 4, so Cargo wrote format 3.
    #[test]
    fn reads_format_3() {
        let lockfile = read(include_str!("../tests/lockfiles/single-v3.lock"));

        assert_eq!(lockfile.version, Some(3));
        assert_eq!(
            lockfile.packages,
            vec![
                package("itoa", "1.0.19", Some(CRATES_IO)),
                package("worker", "0.1.0", None),
            ]
        );
    }

    /// This repository's own lockfile, a few hundred packages with the
    /// framework in it: every `[[package]]` table becomes a package.
    #[test]
    fn reads_every_package_of_a_large_lockfile() {
        let text = include_str!("../Cargo.lock");
        let lockfile = read(text);

        assert_eq!(lockfile.packages.len(), text.matches("[[package]]").count());
        assert!(lockfile.packages.len() > 100);
        assert!(
            lockfile
                .packages
                .contains(&package("larabug", env!("CARGO_PKG_VERSION"), None))
        );
        assert!(
            lockfile
                .packages
                .iter()
                .filter(|package| package.name != "larabug")
                .all(|package| package.source.is_some())
        );
    }

    /// Format 1, which Cargo wrote until 2019: dependencies with their source,
    /// and the checksums in a `[metadata]` table at the end.
    #[test]
    fn reads_format_1() {
        let lockfile = read(
            r#"[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "itoa 0.4.8 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "itoa"
version = "0.4.8"
source = "registry+https://github.com/rust-lang/crates.io-index"

[metadata]
"checksum itoa 0.4.8 (registry+https://github.com/rust-lang/crates.io-index)" = "b71991ff56294aa922b450139ee08b3bfc70982c6b2c7562771375cf73542dd4"
"#,
        );

        assert_eq!(lockfile.version, None);
        assert_eq!(
            lockfile.packages,
            vec![
                package("app", "0.1.0", None),
                package("itoa", "0.4.8", Some(CRATES_IO)),
            ]
        );
    }

    #[test]
    fn leaves_out_unused_patches_and_incomplete_packages() {
        let lockfile = read(
            r#"version = 4

[[package]]
name = "no-version"

[[package]]
version = "1.0.0"

[[package]]
name = "kept"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[patch.unused]]
name = "unused"
version = "2.0.0"
"#,
        );

        assert_eq!(
            lockfile.packages,
            vec![package("kept", "1.0.0", Some(CRATES_IO))]
        );
    }

    #[test]
    fn reads_the_strings_toml_allows() {
        assert_eq!(string_value(r#""plain""#), Some("plain".to_string()));
        assert_eq!(
            string_value(r#""with \"quotes\" and \\""#),
            Some(r#"with "quotes" and \"#.to_string())
        );
        assert_eq!(string_value(r#""café""#), Some("café".to_string()));
        assert_eq!(
            string_value(r#""value" # a comment"#),
            Some("value".to_string())
        );
        assert_eq!(
            string_value("'literal \\n'"),
            Some("literal \\n".to_string())
        );
        assert_eq!(string_value("4"), None);
        assert_eq!(string_value("["), None);
        assert_eq!(string_value(r#""never closed"#), None);
        assert_eq!(string_value(r#""\u12""#), None);
    }

    #[test]
    fn reads_nothing_from_what_is_not_a_lockfile() {
        assert_eq!(read(""), Lockfile::default());
        assert_eq!(read("{\"packages\": []}").packages, Vec::new());
        assert_eq!(read("[[package]]\nname = \n").packages, Vec::new());
        assert_eq!(read("\u{0}\u{ffff}[[[[\n= = =").packages, Vec::new());
    }
}
