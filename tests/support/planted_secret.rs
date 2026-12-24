//! Generates text with a secret in it, written the ways secrets turn up in real sessions.

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::json;

#[derive(Clone, Debug)]
pub struct PlantedSecret {
    pub text: String,
    secret: String,
}

impl PlantedSecret {
    /// A piece of the secret, in case only part of it was hidden.
    pub fn leaked_piece(&self, output: &str) -> Option<&str> {
        self.pieces().find(|piece| output.contains(piece))
    }

    pub fn pieces(&self) -> impl Iterator<Item = &str> {
        self.secret
            .split(|c: char| !c.is_ascii_alphanumeric())
            .flat_map(|run| (8..=run.len()).filter_map(move |end| run.get(end.checked_sub(8)?..end)))
    }
}

pub fn planted_secret() -> impl Strategy<Value = PlantedSecret> {
    let before = select(vec![" ", "\n", "\t", "\r\n", ", ", "; ", "&", "(", "{"]);
    let after = select(vec![" ", "\n", "\t", "\r\n", ", ", "; ", ")", "}", "\" ", ""]);
    (
        surroundings(),
        before,
        written_secret(),
        after,
        surroundings(),
        0..4_usize,
    )
        .prop_map(|(start, before, (written, secret), after, end, json_depth)| {
            let text = format!("{start}{before}{written}{after}{end}");
            PlantedSecret {
                text: (0..json_depth).fold(text, |inner, _| json!({ "content": inner }).to_string()),
                secret,
            }
        })
}

/// Text that looks like it holds a secret but doesn't, which must not hide the one that does. It leaves no quote
/// open, because then nobody can tell where the next quoted value starts.
fn surroundings() -> impl Strategy<Value = String> {
    let fragments = vec![
        "TOKEN_FILE=/run/t",
        "your token is",
        "mytoken=x",
        "token: $TOKEN",
        "password=",
        "password: \"\"",
        "secret=[a]",
        "api_key:",
        "Bearer",
        "-----BEGIN CERTIFICATE-----",
        "https://example.com/?q=1",
        "it's",
        "\\",
        "C:\\new",
        "héllo 🚀",
        "{",
        "= :",
    ];
    vec(select(fragments), 0..4).prop_map(|words| words.join(" "))
}

/// The text that carries the secret, and the secret.
fn written_secret() -> impl Strategy<Value = (String, String)> {
    prop_oneof![
        unquoted_assignment(),
        json_field(),
        shell_quoted_assignment(),
        prefixed_token(),
        bearer_header(),
        basic_credentials(),
        url_password(),
        private_key(),
    ]
}

/// Letters in every stretch of eight characters, so that a piece can't turn up elsewhere by chance.
const WORD: &str = "([A-Za-z]{4}[0-9]){2,4}";

fn words_joined_by(joints: &'static [&'static str]) -> impl Strategy<Value = String> {
    (WORD, vec((select(joints), WORD), 0..3)).prop_map(|(first, rest)| {
        rest.into_iter()
            .fold(first, |joined, (joint, word)| format!("{joined}{joint}{word}"))
    })
}

fn secret_name() -> impl Strategy<Value = &'static str> {
    select(vec![
        "api_key",
        "APIKEY",
        "SECRET_KEY",
        "access_token",
        "GITHUB_TOKEN",
        "refresh_token",
        "db_password",
        "Password",
        "passwd",
        "private_key",
        "privateKey",
        "client_secret",
        "clientSecret",
        "accessToken",
        "dbPassword",
        "x-api-key",
        "secret-key",
        "AWS_SECRET_ACCESS_KEY",
        "PGPASSWORD",
        "MYSQL_PWD",
        "GITHUBTOKEN",
        "authtoken",
        "dbpassword",
        "secretAccessKey",
        "token",
        "secret",
    ])
}

fn unquoted_assignment() -> impl Strategy<Value = (String, String)> {
    let value = words_joined_by(&["-", "_", ".", "/", "+", "=", ":", "@", "!", "#", "%"]);
    (secret_name(), select(vec!["=", ":", ": ", " = "]), value)
        .prop_map(|(name, separator, value)| (format!("{name}{separator}{value}"), value))
}

fn json_field() -> impl Strategy<Value = (String, String)> {
    let value = words_joined_by(&[" ", "\"", "'", "\\", ",", ";", "}", "\n", "é"]);
    (secret_name(), select(vec![":", ": "]), value)
        .prop_map(|(name, separator, value)| (format!("\"{name}\"{separator}{}", json!(value)), value))
}

fn shell_quoted_assignment() -> impl Strategy<Value = (String, String)> {
    (secret_name(), words_joined_by(&[" ", "\"", ",", ";", ")", "$"]))
        .prop_map(|(name, value)| (format!("{name}='{value}'"), value))
}

fn prefixed_token() -> impl Strategy<Value = (String, String)> {
    let prefix = select(vec![
        "sk-ant-api03-",
        "sk-proj-",
        "sk-",
        "ghp_",
        "gho_",
        "ghr_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "AKIA",
        "ASIA",
        "AIza",
        "xapp-",
        "xoxb-",
        "xoxp-",
    ]);
    (prefix, "([A-Za-z]{4}[0-9]){4,8}").prop_map(|(prefix, token)| (format!("{prefix}{token}"), token))
}

fn bearer_header() -> impl Strategy<Value = (String, String)> {
    (select(vec!["Bearer", "bearer", "BEARER"]), "([A-Za-z]{4}[0-9]){3,8}")
        .prop_map(|(scheme, token)| (format!("Authorization: {scheme} {token}"), token))
}

fn basic_credentials() -> impl Strategy<Value = (String, String)> {
    let around = select(vec![
        ("Authorization: ", "\r\n"),
        ("-H 'authorization:", "'"),
        ("-H \"Proxy-Authorization: ", "\""),
        ("\"Authorization\": \"", "\""),
        ("(\"AUTHORIZATION\", \"", "\")"),
        ("AUTH='", "'"),
    ]);
    let scheme = select(vec!["Basic ", "basic ", "BASIC  ", "Basic%20"]);
    let password = words_joined_by(&["-", "_", ".", "+", "=", ":", "@", "!", "%", "&", " ", ">", "?", "é"]);
    let user = select(vec!["", "sam", "sam@example.com"]);
    // `echo` adds a newline to what it encodes.
    let end = select(vec!["", "\n"]);
    (around, scheme, user, password, end).prop_map(|((before, after), scheme, user, password, end)| {
        let mut credentials = base64(&format!("{user}:{password}{end}"));
        if scheme.ends_with("%20") {
            credentials = credentials.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D");
        }
        (format!("{before}{scheme}{credentials}{after}"), credentials)
    })
}

fn base64(text: &str) -> String {
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let bits: Vec<char> = text
        .bytes()
        .flat_map(|byte| format!("{byte:08b}").into_bytes())
        .map(char::from)
        .collect();
    let encoded: String = bits
        .chunks(6)
        .map(|sextet| format!("{:0<6}", sextet.iter().collect::<String>()))
        .filter_map(|sextet| ALPHABET.chars().nth(usize::from_str_radix(&sextet, 2).ok()?))
        .collect();
    let padded = encoded.len().next_multiple_of(4);
    format!("{encoded:=<padded$}")
}

fn url_password() -> impl Strategy<Value = (String, String)> {
    let scheme = select(vec!["postgres", "postgresql+asyncpg", "redis", "https"]);
    let password = words_joined_by(&["-", "_", ".", "+", "=", ":", "@", "!", "%", "&"]);
    (scheme, select(vec!["", "sam", "x-access-token"]), password)
        .prop_map(|(scheme, user, password)| (format!("{scheme}://{user}:{password}@host:5432/app"), password))
}

fn private_key() -> impl Strategy<Value = (String, String)> {
    let kind = select(vec!["", "RSA ", "EC ", "OPENSSH "]);
    let lines = vec("([A-Za-z]{4}[0-9]){12}[A-Za-z+/]{4}", 1..4);
    (kind, lines, any::<bool>()).prop_map(|(kind, lines, cut_off)| {
        let body = lines.join("\n");
        let footer = if cut_off {
            String::new()
        } else {
            format!("\n-----END {kind}PRIVATE KEY-----")
        };
        (format!("-----BEGIN {kind}PRIVATE KEY-----\n{body}{footer}"), body)
    })
}
