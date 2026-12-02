// error type that carries the localized text for UI display alongside the English text for setup logs
use std::borrow::Cow;
use std::fmt;

#[derive(Clone, Debug)]
pub struct SetupError {
    pub shown: String,
    pub english: Option<String>,
    pub is_aggregate: bool,
}

impl SetupError {
    pub fn new(shown: impl Into<String>, english: impl Into<String>) -> Self {
        Self {
            shown: shown.into(),
            english: Some(english.into()),
            is_aggregate: false,
        }
    }

    pub fn from_text(t: crate::setup_locale::Text) -> Self {
        Self::new(t.shown, t.english)
    }

    pub fn aggregate(shown: impl Into<String>, english: impl Into<String>) -> Self {
        Self {
            shown: shown.into(),
            english: Some(english.into()),
            is_aggregate: true,
        }
    }

    pub fn plain(msg: impl Into<String>) -> Self {
        Self {
            shown: msg.into(),
            english: None,
            is_aggregate: false,
        }
    }

    pub fn message(&self) -> &str {
        &self.shown
    }

    pub fn english(&self) -> Cow<'_, str> {
        match &self.english {
            Some(e) if !e.is_empty() => Cow::Borrowed(e.as_str()),
            _ => Cow::Owned(crate::setup_locale::to_english(&self.shown)),
        }
    }
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

impl std::error::Error for SetupError {}

impl From<std::io::Error> for SetupError {
    fn from(e: std::io::Error) -> Self {
        Self::plain(e.to_string())
    }
}

impl From<String> for SetupError {
    fn from(s: String) -> Self {
        Self::plain(s)
    }
}

impl From<&str> for SetupError {
    fn from(s: &str) -> Self {
        Self::plain(s)
    }
}

impl From<serde_json::Error> for SetupError {
    fn from(e: serde_json::Error) -> Self {
        Self::plain(e.to_string())
    }
}

impl From<zip::result::ZipError> for SetupError {
    fn from(e: zip::result::ZipError) -> Self {
        Self::plain(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_shown_english_and_aggregate_flag() {
        let e = SetupError::new("Bonjour", "Hello");
        assert_eq!(e.message(), "Bonjour");
        assert_eq!(e.english(), "Hello");
        assert!(!e.is_aggregate);

        let agg = SetupError::aggregate("Echec", "Failed");
        assert!(agg.is_aggregate);
        assert_eq!(agg.english(), "Failed");

        let plain = SetupError::plain("plain error");
        assert_eq!(plain.message(), "plain error");
        assert_eq!(plain.english(), "plain error");
    }
}
