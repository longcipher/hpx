//! Page content accessors, profile application, cookies, and extraction.

use std::sync::Arc;

use super::{Page, query_selector};
#[cfg(feature = "v8")]
use crate::js_runtime::runtime::BrowserJsRuntime;
use crate::{
    challenge::{ChallengeVerdict, EngineClass},
    dom::Dom,
    net::NetConfig,
    page::PageError,
    resource_loader::NetworkResource,
    stealth::StealthProfile,
};

impl Page {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "keeps the asynchronous page API consistent"
    )]
    pub async fn title_async(&self) -> Result<String, PageError> {
        Ok(self.title.clone())
    }

    /// Synchronous title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Current URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// HTTP status of the last main-document response.
    #[must_use]
    pub fn status_code(&self) -> u16 {
        self.last_status
    }

    /// Response headers of the last main-document response.
    #[must_use]
    pub fn response_headers(&self) -> &[(String, String)] {
        &self.last_headers
    }

    /// Body of the last main-document response.
    #[must_use]
    pub fn last_response_body(&self) -> &[u8] {
        &self.last_response_body
    }

    /// Drain the subresource network log for the current navigation.
    #[must_use]
    pub fn take_network_log(&mut self) -> Vec<NetworkResource> {
        std::mem::take(&mut self.network_log)
    }

    /// MIME type of the last main-document response.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.last_mime_type
    }

    /// Whether stealth globals are enabled for this page.
    pub fn stealth(&self) -> bool {
        self.stealth
    }

    /// Apply a stealth profile's fields as JS globals and run page init.
    ///
    /// This sets `navigator.userAgent`, `navigator.platform`, screen
    /// dimensions, GPU info, and other fingerprint globals from the
    /// profile, then calls `__hpx_init()` to wire them into the
    /// JavaScript environment.
    #[cfg(feature = "v8")]
    pub fn set_profile(&mut self, profile: StealthProfile) {
        self.client = None;
        self.emulation = profile.http_emulation();
        self.apply_profile_network(&profile);
        self.csp_enforced = profile.enforce_csp;
        self.ensure_js_runtime();
        if let Some(ref mut rt) = self.js_runtime {
            rt.set_user_agent(&profile.user_agent);
            rt.set_platform(&profile.platform, &profile.os_name, &profile.os_version);
            rt.set_stealth(true);
            rt.apply_profile(&profile);
            rt.run_page_init();
        }
        self.profile = Some(profile);
        #[cfg(feature = "v8")]
        self.refresh_fetch_client();
        self.sync_runtime_csp();
    }

    /// Apply the profile's `proxy` field to this page.
    ///
    /// An explicit [`Page::set_proxy`] wins; the profile proxy is only a
    /// default for profile-driven configuration (JSON config files, CDP
    /// `Emulation.setUserAgentOverride`-style flows). A malformed proxy URL is
    /// logged and ignored — the rest of the profile still applies.
    pub(super) fn apply_profile_network(&self, profile: &StealthProfile) {
        if self.explicit_proxy {
            return;
        }
        let Some(proxy_url) = profile.proxy.as_deref() else {
            return;
        };
        match hpx::Proxy::all(proxy_url) {
            Ok(proxy) => {
                self.net_config.store(Arc::new(NetConfig {
                    proxy: Some(proxy),
                    allow_private_network: self.net_config.load().allow_private_network,
                }));
            }
            Err(e) => tracing::warn!(
                proxy = proxy_url,
                error = %e,
                "stealth profile has an invalid proxy URL; ignoring"
            ),
        }
    }

    /// Page HTML content.
    pub fn content(&self) -> &str {
        &self.html
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "keeps the asynchronous page API consistent"
    )]
    pub async fn text_content(&self) -> Result<String, PageError> {
        Ok(self.dom.text_content(self.dom.document()))
    }

    /// Convert the current document HTML to Markdown.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        crate::markdown::html_to_markdown(&self.html)
    }

    /// Cookies visible to `url` from the page's persistent session.
    pub async fn cookies_for(&self, url: &str) -> Vec<crate::net::cookies::CookieSnapshot> {
        let Ok(url) = url::Url::parse(url) else {
            return Vec::new();
        };
        let jar = self.session.cookies.lock().await;
        jar.snapshots_for(&url)
    }

    /// All cookies in the page's persistent session.
    pub async fn all_cookies(&self) -> Vec<crate::net::cookies::CookieSnapshot> {
        let jar = self.session.cookies.lock().await;
        jar.all_snapshots()
    }

    /// Inject a Set-Cookie-style header into the page's cookie jar.
    pub async fn set_cookie(&self, url: &str, cookie: &str) {
        let Ok(url) = url::Url::parse(url) else {
            return;
        };
        let mut jar = self.session.cookies.lock().await;
        jar.set_cookies(&url, &[cookie.to_string()]);
    }

    /// Console messages captured by the page runtime so far.
    #[cfg(feature = "v8")]
    pub fn console_messages(&mut self) -> Vec<crate::js_runtime::state::ConsoleMessage> {
        self.ensure_js_runtime();
        self.js_runtime
            .as_mut()
            .map_or_default(BrowserJsRuntime::console_output)
    }

    /// Build the AccessKit accessibility tree for the resolved document.
    #[cfg(feature = "a11y")]
    pub fn accessibility_tree_update(&mut self) -> accesskit::TreeUpdate {
        let mut engine = crate::layout::LayoutEngine::new(self.viewport);
        engine.compute(&mut self.dom);
        self.dom.inner().build_accessibility_tree()
    }

    /// Build the AccessKit accessibility tree as JSON.
    #[cfg(feature = "a11y")]
    pub fn accessibility_tree(&mut self) -> serde_json::Value {
        serde_json::to_value(self.accessibility_tree_update()).unwrap_or(serde_json::Value::Null)
    }

    /// Visible text after applying `policy` to the resolved layout.
    pub fn visible_text(&mut self, policy: crate::visibility::VisibilityPolicy) -> String {
        crate::visibility::visible_text_with_layout(
            &mut self.dom,
            crate::layout::Viewport::default(),
            policy,
        )
    }

    /// Readability-style article extraction over the rendered HTML.
    #[cfg(feature = "extract")]
    pub fn extract_article(
        &self,
        options: &crate::article::ExtractOptions,
    ) -> Result<crate::article::Article, crate::article::ExtractError> {
        crate::article::extract_article(&self.html, &self.url, options)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "keeps the asynchronous page API consistent"
    )]
    pub async fn text_of(&self, selector: &str) -> Result<String, PageError> {
        if let Some(id) = query_selector(&self.dom, selector) {
            Ok(self.dom.text_content(id))
        } else {
            Err(PageError::ElementNotFound)
        }
    }

    /// Synchronous element check.
    pub fn has_element(&self, selector: &str) -> bool {
        self.dom
            .query_selector(self.dom.document(), selector)
            .is_ok_and(|node| node.is_some())
    }

    /// Challenge classification result.
    pub fn challenge_verdict(&self) -> ChallengeVerdict {
        self.challenge_class.verdict
    }

    /// Full challenge classification.
    pub fn engine_class(&self) -> &EngineClass {
        &self.challenge_class
    }

    pub fn dom(&self) -> &Dom {
        &self.dom
    }
}
