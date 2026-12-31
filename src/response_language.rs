use std::error::Error;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ResponseLanguage {
    #[default]
    Auto,
    Chinese,
    English,
    Japanese,
    Korean,
    Spanish,
    French,
    German,
    Portuguese,
}

impl ResponseLanguage {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Auto,
        Self::Chinese,
        Self::English,
        Self::Japanese,
        Self::Korean,
        Self::Spanish,
        Self::French,
        Self::German,
        Self::Portuguese,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Chinese => "zh",
            Self::English => "en",
            Self::Japanese => "ja",
            Self::Korean => "ko",
            Self::Spanish => "es",
            Self::French => "fr",
            Self::German => "de",
            Self::Portuguese => "pt",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (follow user)",
            Self::Chinese => "中文",
            Self::English => "English",
            Self::Japanese => "日本語",
            Self::Korean => "한국어",
            Self::Spanish => "Español",
            Self::French => "Français",
            Self::German => "Deutsch",
            Self::Portuguese => "Português",
        }
    }

    pub(crate) fn instruction(self) -> String {
        const SUFFIX: &str = " If the user explicitly asks for another language or a translation, follow that request.";
        match self {
            Self::Auto => "Response-language preference: Auto (follow user). Match the language of the user's latest natural-language request in user-visible prose. If the user explicitly asks for another language or a translation, follow that request.".to_owned(),
            _ => format!(
                "Response-language preference: {}. Use {} for user-visible prose by default.{}",
                self.label(),
                self.language_name(),
                SUFFIX,
            ),
        }
    }

    fn language_name(self) -> &'static str {
        match self {
            Self::Auto => "the user's latest natural-language request",
            Self::Chinese => "Chinese",
            Self::English => "English",
            Self::Japanese => "Japanese",
            Self::Korean => "Korean",
            Self::Spanish => "Spanish",
            Self::French => "French",
            Self::German => "German",
            Self::Portuguese => "Portuguese",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidResponseLanguage;

impl fmt::Display for InvalidResponseLanguage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .write_str("response language must be one of auto, zh, en, ja, ko, es, fr, de, or pt")
    }
}

impl Error for InvalidResponseLanguage {}

impl FromStr for ResponseLanguage {
    type Err = InvalidResponseLanguage;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "zh" => Ok(Self::Chinese),
            "en" => Ok(Self::English),
            "ja" => Ok(Self::Japanese),
            "ko" => Ok(Self::Korean),
            "es" => Ok(Self::Spanish),
            "fr" => Ok(Self::French),
            "de" => Ok(Self::German),
            "pt" => Ok(Self::Portuguese),
            _ => Err(InvalidResponseLanguage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_options_round_trip_with_labels() {
        let expected = [
            ("auto", "Auto (follow user)"),
            ("zh", "中文"),
            ("en", "English"),
            ("ja", "日本語"),
            ("ko", "한국어"),
            ("es", "Español"),
            ("fr", "Français"),
            ("de", "Deutsch"),
            ("pt", "Português"),
        ];
        assert_eq!(ResponseLanguage::ALL.len(), expected.len());
        for (language, (value, label)) in ResponseLanguage::ALL.iter().zip(expected) {
            assert_eq!(language.as_str(), value);
            assert_eq!(language.label(), label);
            assert_eq!(value.parse::<ResponseLanguage>().unwrap(), *language);
        }
    }
}
