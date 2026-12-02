use std::fmt;
use std::str::FromStr;

/// Where an application reports to, and as whom.
///
/// The same string the PHP SDK reads from `LB_DSN`:
/// `https://login-key:project-key@www.larabug.com/api/log`. The login key is
/// the account's, the project key is the application's.
#[derive(Clone, PartialEq, Eq)]
pub struct Dsn {
    login_key: String,
    project_key: String,
    server: String,
}

/// Why a string is not a DSN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DsnError {
    /// No `scheme://` at the start, or a scheme other than http or https.
    Scheme,
    /// No `login-key:project-key@` before the host, or one of the two is empty.
    Keys,
    /// Nothing where the host should be.
    Host,
}

impl Dsn {
    /// The account's key.
    pub fn login_key(&self) -> &str {
        &self.login_key
    }

    /// The application's key.
    pub fn project_key(&self) -> &str {
        &self.project_key
    }

    /// The address reports are posted to, without the keys.
    ///
    /// The port is kept: without it a local or self hosted LaraBug on anything
    /// but 80 or 443 is unreachable.
    pub fn server(&self) -> &str {
        &self.server
    }
}

impl FromStr for Dsn {
    type Err = DsnError;

    fn from_str(dsn: &str) -> Result<Self, Self::Err> {
        let dsn = dsn.trim();

        let (scheme, rest) = dsn.split_once("://").ok_or(DsnError::Scheme)?;
        if scheme != "https" && scheme != "http" {
            return Err(DsnError::Scheme);
        }

        // The keys end at the last `@` before the path: a key never holds a
        // slash, and a path may hold an `@`.
        let (authority, path) = match rest.find('/') {
            Some(slash) => rest.split_at(slash),
            None => (rest, ""),
        };
        let (keys, host) = authority.rsplit_once('@').ok_or(DsnError::Keys)?;
        let (login_key, project_key) = keys.split_once(':').ok_or(DsnError::Keys)?;

        if login_key.is_empty() || project_key.is_empty() {
            return Err(DsnError::Keys);
        }
        if host.is_empty() || host.starts_with(':') {
            return Err(DsnError::Host);
        }

        Ok(Self {
            login_key: login_key.to_string(),
            project_key: project_key.to_string(),
            server: format!("{scheme}://{host}{path}"),
        })
    }
}

/// The keys are secrets, so a DSN never prints them: not in a log line, not in
/// a panic message that quotes the configuration.
impl fmt::Debug for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dsn")
            .field("login_key", &"[hidden]")
            .field("project_key", &"[hidden]")
            .field("server", &self.server)
            .finish()
    }
}

impl fmt::Display for DsnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let expected = "expected https://login-key:project-key@host/path";

        match self {
            Self::Scheme => write!(f, "the DSN must start with https:// or http://, {expected}"),
            Self::Keys => write!(f, "the DSN has no login key and project key, {expected}"),
            Self::Host => write!(f, "the DSN has no host, {expected}"),
        }
    }
}

impl std::error::Error for DsnError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_keys_and_the_server() {
        let dsn: Dsn = "https://abc123:def456@www.larabug.com/api/log"
            .parse()
            .unwrap();

        assert_eq!(dsn.login_key(), "abc123");
        assert_eq!(dsn.project_key(), "def456");
        assert_eq!(dsn.server(), "https://www.larabug.com/api/log");
    }

    #[test]
    fn keeps_the_port_of_a_local_server() {
        let dsn: Dsn = " http://a:b@127.0.0.1:8080/api/log ".parse().unwrap();

        assert_eq!(dsn.server(), "http://127.0.0.1:8080/api/log");
    }

    #[test]
    fn works_without_a_path() {
        let dsn: Dsn = "https://a:b@larabug.test".parse().unwrap();

        assert_eq!(dsn.server(), "https://larabug.test");
    }

    #[test]
    fn refuses_what_is_not_a_dsn() {
        assert_eq!("".parse::<Dsn>(), Err(DsnError::Scheme));
        assert_eq!(
            "www.larabug.com/api/log".parse::<Dsn>(),
            Err(DsnError::Scheme)
        );
        assert_eq!(
            "ftp://a:b@larabug.com".parse::<Dsn>(),
            Err(DsnError::Scheme)
        );
        assert_eq!(
            "https://www.larabug.com/api/log".parse::<Dsn>(),
            Err(DsnError::Keys)
        );
        assert_eq!(
            "https://onlyone@larabug.com".parse::<Dsn>(),
            Err(DsnError::Keys)
        );
        assert_eq!("https://:b@larabug.com".parse::<Dsn>(), Err(DsnError::Keys));
        assert_eq!("https://a:@larabug.com".parse::<Dsn>(), Err(DsnError::Keys));
        assert_eq!("https://a:b@".parse::<Dsn>(), Err(DsnError::Host));
        assert_eq!("https://a:b@:8080/api".parse::<Dsn>(), Err(DsnError::Host));
    }

    #[test]
    fn never_prints_the_keys() {
        let dsn: Dsn = "https://abc123:def456@www.larabug.com/api/log"
            .parse()
            .unwrap();
        let printed = format!("{dsn:?}");

        assert!(!printed.contains("abc123"));
        assert!(!printed.contains("def456"));
        assert!(printed.contains("www.larabug.com"));
    }
}
