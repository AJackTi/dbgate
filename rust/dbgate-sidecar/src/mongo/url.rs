//! Connection parameters. Everything what is not supported is left to the JS driver.

use serde_json::Value;

use crate::tls::TlsOptions;

#[derive(Debug, Clone)]
pub struct Credentials {
    pub user: String,
    pub password: String,
    pub source: String,
    /// Negotiated with the server, when it is not set
    pub mechanism: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub credentials: Option<Credentials>,
    pub tls: Option<TlsOptions>,
}

/// Port of decodeURIComponent
fn decode(text: &str) -> Option<String> {
    let mut res = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            res.push(byte);
            continue;
        }
        let digits = [bytes.next()?, bytes.next()?];
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let digits = std::str::from_utf8(&digits).ok()?;
        res.push(u8::from_str_radix(digits, 16).ok()?);
    }
    String::from_utf8(res).ok()
}

/// Names which have the same meaning in the driver. Others could be parsed there in a different way (eg. `HOST`, `::1`).
fn is_simple_host(host: &str) -> bool {
    !host.is_empty()
        && host.bytes().all(|x| {
            x.is_ascii_lowercase() || x.is_ascii_digit() || matches!(x, b'-' | b'.' | b'_')
        })
}

/// The same as in the template string of the JS driver
fn template_value(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::String(x) => x.clone(),
        other => other.to_string(),
    }
}

impl Options {
    /// Error is a reason why the connection is not supported.
    pub fn new(connection: &Value) -> Result<Options, String> {
        let database = connection["database"].as_str().unwrap_or_default();
        let mut options = if crate::sqltree::is_truthy(&connection["useDatabaseUrl"]) {
            Options::parse_url(connection["databaseUrl"].as_str().unwrap_or_default())?
        } else {
            let server = connection["server"].as_str().unwrap_or_default();
            let port = crate::db::text(&connection["port"]).unwrap_or_default();
            let credentials = crate::db::text(&connection["user"]).map(|user| Credentials {
                user,
                password: match connection.get("password") {
                    Some(password) => template_value(password),
                    None => "undefined".into(),
                },
                source: "admin".into(),
                mechanism: None,
            });
            let host = server.to_lowercase();
            if !is_simple_host(&host) {
                return Err("format of the server name".into());
            }
            Options {
                host,
                port: port.parse().map_err(|_| "format of the port")?,
                database: String::new(),
                credentials,
                tls: None,
            }
        };
        if !database.is_empty() {
            options.database = database.to_string();
        }
        if options.database.is_empty() {
            options.database = "test".into();
        }
        let is_valid_name = |x: &str| !x.contains(['\0', ' ', '.', '$', '/', '\\', '"']);
        if !is_valid_name(&options.database) {
            return Err("name of the database".into());
        }
        if connection["ssl"].is_object() {
            let tls = crate::db::tls_options(connection, true).map_err(|x| x.to_string())?;
            options.tls = tls.map(|x| TlsOptions {
                // unlike in other drivers, a missing value means that the certificate is not verified
                reject_unauthorized: crate::sqltree::is_truthy(
                    &connection["ssl"]["rejectUnauthorized"],
                ),
                ..x
            });
        }
        Ok(options)
    }

    fn parse_url(url: &str) -> Result<Options, String> {
        let error = || "format of the connection string".to_string();
        let rest = url.strip_prefix("mongodb://").ok_or_else(error)?;
        let (address, rest) = rest.split_once('/').unwrap_or((rest, ""));
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if [address, path].iter().any(|x| x.contains(['?', '#', ' '])) || query.contains('#') {
            return Err(error());
        }
        let (login, address) = match address.rsplit_once('@') {
            Some((login, address)) => (Some(login), address),
            None => (None, address),
        };
        let (host, port) = address.rsplit_once(':').unwrap_or((address, "27017"));
        if !is_simple_host(host) {
            return Err("more servers or a format of the server name".into());
        }
        let path = decode(path).ok_or_else(error)?;
        let mut options = Options {
            host: host.into(),
            port: port.parse().map_err(|_| error())?,
            database: path.clone(),
            credentials: None,
            tls: None,
        };
        let mut source = None;
        let mut mechanism = None;
        for item in query.split('&').filter(|x| !x.is_empty()) {
            let (name, value) = item.split_once('=').ok_or_else(error)?;
            let value = value.replace('+', " ");
            let value = decode(&value).ok_or_else(error)?;
            let is_valid = match name {
                "authSource" => {
                    source = Some(value.clone());
                    !value.is_empty()
                }
                "authMechanism" => {
                    mechanism = Some(value.clone());
                    matches!(value.as_str(), "SCRAM-SHA-1" | "SCRAM-SHA-256")
                }
                // these don't change anything, when there is only one server
                "appName" => !value.is_empty(),
                "directConnection" | "retryWrites" | "retryReads" => {
                    matches!(value.as_str(), "true" | "false")
                }
                "tls" | "ssl" => value == "false",
                "serverSelectionTimeoutMS" => value.parse::<u32>().is_ok_and(|x| x > 0),
                _ => false,
            };
            if !is_valid {
                return Err(format!("option {name} of the connection string"));
            }
        }
        if let Some(login) = login {
            let (user, password) = login.split_once(':').unwrap_or((login, ""));
            if login.contains([':', '@']) && (password.contains([':', '@']) || user.is_empty()) {
                return Err(error());
            }
            let default_source = if path.is_empty() { "admin" } else { &path };
            options.credentials = Some(Credentials {
                user: decode(user).filter(|x| !x.is_empty()).ok_or_else(error)?,
                password: decode(password).ok_or_else(error)?,
                source: source.unwrap_or_else(|| default_source.to_string()),
                mechanism,
            });
        } else if source.is_some() || mechanism.is_some() {
            return Err("authentication without a user".into());
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(url: &str) -> Result<Options, String> {
        Options::new(&json!({ "useDatabaseUrl": true, "databaseUrl": url }))
    }

    #[test]
    fn urls() {
        let options = parse("mongodb://a%40b:p%2Fw@host.net:1234/db?authSource=x").unwrap();
        assert_eq!((options.host.as_str(), options.port), ("host.net", 1234));
        assert_eq!(options.database, "db");
        let credentials = options.credentials.unwrap();
        assert_eq!(credentials.user, "a@b");
        assert_eq!(credentials.password, "p/w");
        assert_eq!(credentials.source, "x");
        let options = parse("mongodb://localhost").unwrap();
        assert_eq!((options.port, options.database.as_str()), (27017, "test"));
        assert_eq!(
            parse("mongodb://u:p@h/db")
                .unwrap()
                .credentials
                .unwrap()
                .source,
            "db"
        );
        for url in [
            "mongodb+srv://host/db",
            "mongodb://a,b/db",
            "mongodb://a:1,b:2/db",
            "mongodb://host/db?replicaSet=rs",
            "mongodb://host/db?tls=true",
            "mongodb://u:p%zz@host/db",
            "mongodb://[::1]/db",
            "mongodb://u:p:q@host/db",
            "",
        ] {
            assert!(parse(url).is_err(), "{url}");
        }
    }
}
