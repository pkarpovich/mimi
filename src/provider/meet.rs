use url::Url;

use crate::provider::{Provider, UserAgent};

const HOST: &str = "meet.google.com";

pub struct Meet;

impl Provider for Meet {
    fn name(&self) -> &'static str {
        "meet"
    }

    fn claims(&self, url: &Url) -> Option<Url> {
        if url.scheme() != "https" {
            return None;
        }
        let host = url.host_str()?;
        if host != HOST {
            return None;
        }
        Some(url.clone())
    }

    fn user_agent(&self) -> UserAgent {
        UserAgent::Safari
    }

    fn script(&self) -> &'static str {
        include_str!("meet.js")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).expect("a valid url")
    }

    #[test]
    fn a_meeting_link_is_opened_as_it_is() {
        let link = url("https://meet.google.com/abc-defg-hij?authuser=1");
        assert_eq!(Meet.claims(&link), Some(link));
    }

    #[test]
    fn a_link_on_another_host_is_not_a_meeting() {
        assert_eq!(
            Meet.claims(&url("https://meet.google.com.example.org/abc")),
            None
        );
        assert_eq!(Meet.claims(&url("https://accounts.google.com/")), None);
    }

    #[test]
    fn a_plain_http_link_is_not_opened() {
        assert_eq!(
            Meet.claims(&url("http://meet.google.com/abc-defg-hij")),
            None
        );
    }
}
