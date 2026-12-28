//! Utilities for topics and topic filters.

use memchr::{memchr2, memchr2_iter};

use mcutt_core::bytes::{Error, ErrorKind};

/// Validates a Topic Name, the string must already be a valid [`MqttStr`](super::string::MqttStr).
///
/// It must be at least one character long [MQTT-4.7.3-1] and it must not contain wildcard
/// characters [MQTT-4.7.1-1].
pub(crate) fn validate_topic_name(topic: &str) -> Result<(), Error> {
    if topic.is_empty() {
        return Err(Error::new(ErrorKind::Invalid, "topic name is empty"));
    }

    if contains_wildcard_char(topic) {
        return Err(Error::new(
            ErrorKind::Invalid,
            "topic name contains wildcard character",
        ));
    }

    Ok(())
}

/// Validates a Topic Filter, the string must already be a valid [`MqttStr`](super::string::MqttStr).
///
/// It must be at least one character long [MQTT-4.7.3-1] and the wildcards must be in a valid
/// position [MQTT-4.7.1-2] [MQTT-4.7.1-3].
pub(crate) fn validate_topic_filter(filter: &str) -> Result<(), Error> {
    if filter.is_empty() || !has_valid_wildcard(filter) {
        return Err(Error::new(ErrorKind::Invalid, "topic filter"));
    }

    Ok(())
}

pub(crate) fn contains_wildcard_char(topic: &str) -> bool {
    memchr2(b'+', b'#', topic.as_bytes()).is_some()
}

pub(crate) fn has_valid_wildcard(topic: &str) -> bool {
    let bytes = topic.as_bytes();

    memchr2_iter(b'+', b'#', bytes).all(|wild_idx| {
        let is_valid_pre = wild_idx
            .checked_sub(1)
            .and_then(|idx| bytes.get(idx))
            .is_none_or(|c| *c == b'/');

        let is_valid_next = wild_idx
            .checked_add(1)
            .and_then(|idx| bytes.get(idx))
            .is_none_or(|c| *c == b'/' && bytes[wild_idx] == b'+');

        is_valid_pre && is_valid_next
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("a/b")]
    #[case("/")]
    fn not_wildcard_topic(#[case] topic: &str) {
        assert!(has_valid_wildcard(topic));
    }

    #[rstest]
    #[case("#")]
    #[case("sport/#")]
    #[case("sport/tennis/#")]
    fn multi_level_wildcard(#[case] topic: &str) {
        assert!(has_valid_wildcard(topic));
    }

    #[rstest]
    #[case("+/tennis/#")]
    #[case("sport/+/player1")]
    #[case("+")]
    #[case("/+")]
    #[case("+/+")]
    fn single_level_wildcard(#[case] topic: &str) {
        assert!(has_valid_wildcard(topic));
    }

    #[rstest]
    #[case("/foo/+")]
    #[case("/foo/#")]
    fn should_match_wildcard(#[case] topic: &str) {
        assert!(contains_wildcard_char(topic));
    }

    #[rstest]
    #[case("sport/tennis#")]
    #[case("sport/tennis/#/ranking")]
    #[case("sport+")]
    fn invalid_wildcard(#[case] topic: &str) {
        assert!(!has_valid_wildcard(topic));
    }
}
