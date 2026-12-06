mod meet;

use url::Url;

/// UserAgent is the browser a provider's site has to believe it is talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserAgent {
    Safari,
}

/// Provider is one meeting service the window can open and take participant audio from.
pub trait Provider {
    fn name(&self) -> &'static str;

    /// claims answers the address to load when the link belongs to this service.
    fn claims(&self, url: &Url) -> Option<Url>;

    fn user_agent(&self) -> UserAgent;

    /// script is injected into every frame before the page's own code runs.
    fn script(&self) -> &'static str;
}

/// Claim is a link together with the provider that opens it.
pub struct Claim {
    pub provider: &'static dyn Provider,
    pub url: Url,
}

fn providers() -> [&'static dyn Provider; 1] {
    [&meet::Meet]
}

/// claim asks each provider in turn whether the link is its own.
pub fn claim(url: &Url) -> Option<Claim> {
    let mut found = None;
    for provider in providers() {
        let Some(url) = provider.claims(url) else {
            continue;
        };
        found = Some(Claim { provider, url });
        break;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).expect("a valid url")
    }

    #[test]
    fn a_meet_link_is_claimed_by_the_meet_provider() {
        let Some(Claim { provider, url }) = claim(&url("https://meet.google.com/abc-defg-hij"))
        else {
            panic!("the link was not claimed");
        };
        assert_eq!(provider.name(), "meet");
        assert_eq!(url.as_str(), "https://meet.google.com/abc-defg-hij");
    }

    #[test]
    fn a_link_no_provider_knows_is_not_claimed() {
        assert!(claim(&url("https://example.com/abc-defg-hij")).is_none());
    }
}
