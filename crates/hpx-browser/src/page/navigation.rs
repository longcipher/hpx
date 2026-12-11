//! Navigation, challenge retries, and document response handling.

use std::time::{Duration, Instant};

use super::{DEFAULT_MAX_ITERATIONS, DEFAULT_NAV_BUDGET, Page, cookie_snapshot, tag_to_kind};
#[cfg(feature = "v8")]
use crate::js_runtime::runtime::BrowserJsRuntime;
use crate::{
    challenge::engine_classify,
    net::{HttpClient, RedirectPolicy},
    page::PageError,
};

impl Page {
    /// Navigate to a URL with challenge-aware retry loop.
    ///
    /// Fetch → classify → if challenge detected, retry up to `max_iterations`.
    /// Uses 15s budget by default.
    pub async fn navigate(&mut self, url: &str) -> Result<(), PageError> {
        let client = self.make_client()?;
        self.navigate_inner(url, &client, DEFAULT_MAX_ITERATIONS, DEFAULT_NAV_BUDGET)
            .await?;
        self.apply_pending_navigation().await?;
        Ok(())
    }

    /// Take a navigation requested by script (`location.href = ...`).
    pub fn take_pending_navigation(&mut self) -> Option<String> {
        #[cfg(feature = "v8")]
        {
            self.js_runtime
                .as_mut()
                .and_then(BrowserJsRuntime::take_pending_navigation)
        }
        #[cfg(not(feature = "v8"))]
        {
            None
        }
    }

    /// Follow script-initiated navigations until the page stops requesting
    /// them. Bounded so a `location.href` loop cannot hang the caller.
    pub async fn apply_pending_navigation(&mut self) -> Result<bool, PageError> {
        const MAX_SCRIPT_NAVIGATIONS: usize = 10;
        let mut navigated = false;
        for _ in 0..MAX_SCRIPT_NAVIGATIONS {
            let Some(url) = self.take_pending_navigation() else {
                return Ok(navigated);
            };
            let client = self.make_client()?;
            self.navigate_inner(&url, &client, DEFAULT_MAX_ITERATIONS, DEFAULT_NAV_BUDGET)
                .await?;
            navigated = true;
        }
        Err(PageError::Navigation(
            "too many script-initiated navigations".into(),
        ))
    }

    /// Navigate with a custom solver list.
    ///
    /// Same as `navigate()` but accepts external challenge solvers.
    pub async fn navigate_with_solvers(
        &mut self,
        url: &str,
        solvers: &[&dyn crate::challenge::ChallengeSolver],
    ) -> Result<(), PageError> {
        let client = self.make_client()?;
        self.navigate_with_solvers_inner(
            url,
            &client,
            solvers,
            DEFAULT_MAX_ITERATIONS,
            DEFAULT_NAV_BUDGET,
        )
        .await?;
        self.apply_pending_navigation().await?;
        Ok(())
    }

    /// Warm navigation — reuse existing page state, fetch new URL.
    ///
    /// Faster than cold `navigate()` because it skips profile setup.
    pub async fn navigate_warm(&mut self, url: &str) -> Result<(), PageError> {
        let client = self.make_client()?;
        let resp = client
            .request("GET", url, None, &[], RedirectPolicy::Follow(10))
            .await
            .map_err(PageError::Net)?;
        let html = resp.text();
        let resp_url = resp.url.clone();

        self.reload_html(&html, &resp_url);
        self.apply_response_meta(&resp);
        self.load_subresources().await?;
        self.apply_pending_navigation().await?;
        Ok(())
    }

    /// Copy main-document response metadata onto the page for CDP events.
    pub(super) fn apply_response_meta(&mut self, resp: &crate::net::Response) {
        self.last_status = resp.status;
        self.last_headers = resp
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        self.last_mime_type = resp.headers.get("content-type").map_or_else(
            || "text/html".to_string(),
            |value| value.split(';').next().unwrap_or(value).trim().to_string(),
        );
        self.last_response_body.clone_from(&resp.body);
    }

    /// Apply the metadata and CSP of a main-document response.
    ///
    /// Every navigation attempt (including challenge retries) must go through
    /// this method so the body and CSP always belong to the final document.
    pub(super) fn apply_document_response(&mut self, resp: &crate::net::Response) {
        self.apply_response_meta(resp);
        self.set_csp_headers(
            resp.headers
                .get("content-security-policy")
                .map(String::as_str),
            resp.headers
                .get("content-security-policy-report-only")
                .map(String::as_str),
        );
    }

    /// Core navigate loop with budget and cookie-diff retry.
    pub(super) async fn navigate_inner(
        &mut self,
        url: &str,
        client: &HttpClient,
        max_iterations: u8,
        budget: Duration,
    ) -> Result<(), PageError> {
        self.navigate_with_solvers_inner(url, client, &[], max_iterations, budget)
            .await
    }

    /// Core navigate loop with solver support.
    pub(super) async fn navigate_with_solvers_inner(
        &mut self,
        url: &str,
        client: &HttpClient,
        solvers: &[&dyn crate::challenge::ChallengeSolver],
        max_iterations: u8,
        budget: Duration,
    ) -> Result<(), PageError> {
        self.network_log.clear();
        let t0 = Instant::now();
        let iterations = max_iterations.max(1);

        let previous_url = self.url.clone();
        let previous_html = self.html.clone();
        if previous_url != "about:blank" && !previous_url.is_empty() {
            self.push_history_entry(previous_url, previous_html);
        }
        #[cfg(feature = "cdp")]
        let request_url = if let Some(broker) = self.fetch_broker.clone() {
            match broker.pause(url, "GET", "Document").await {
                crate::protocol::intercept::FetchDecision::Continue { url: Some(url), .. } => url,
                crate::protocol::intercept::FetchDecision::Continue { .. } => url.to_string(),
                crate::protocol::intercept::FetchDecision::Fulfill {
                    status,
                    headers,
                    body,
                } => {
                    self.last_status = status;
                    self.last_headers.clone_from(&headers);
                    let content_type = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                        .map(|(_, value)| value.clone());
                    self.last_mime_type = content_type.as_deref().map_or_else(
                        || "text/html".to_string(),
                        |value| value.split(';').next().unwrap_or(value).trim().to_string(),
                    );
                    self.last_response_body.clone_from(&body);
                    let html = crate::net::decode_body(&body, content_type.as_deref());
                    self.reload_html(&html, url);
                    self.load_subresources().await?;
                    self.push_history_entry(self.url.clone(), self.html.clone());
                    return Ok(());
                }
                crate::protocol::intercept::FetchDecision::Fail(reason) => {
                    return Err(PageError::Navigation(format!(
                        "Fetch.failRequest: {reason}"
                    )));
                }
            }
        } else {
            url.to_string()
        };
        #[cfg(not(feature = "cdp"))]
        let request_url = url.to_string();

        let mut current_resp = client
            .request("GET", &request_url, None, &[], RedirectPolicy::Follow(10))
            .await
            .map_err(PageError::Net)?;
        // The response's Content-Security-Policy governs the document's
        // subresource loads; the report-only variant is parsed but never
        // blocks.
        self.apply_document_response(&current_resp);
        let mut current_html = current_resp.text();
        let mut current_url = current_resp.url.clone();
        let mut cookies_before = cookie_snapshot(client, &current_url).await;

        for iter in 0..iterations {
            if t0.elapsed() >= budget {
                tracing::warn!(
                    iter,
                    elapsed_ms = t0.elapsed().as_millis(),
                    "navigate budget exhausted"
                );
                break;
            }

            self.reload_html(&current_html, &current_url);

            let challenge = engine_classify(&current_html);

            // Clean page — no challenge markers, load sub-resources and return.
            if !challenge.verdict.is_challenge() {
                self.load_subresources().await?;
                self.last_response_body.clone_from(&current_resp.body);
                self.push_history_entry(self.url.clone(), self.html.clone());
                return Ok(());
            }

            // Try registered solvers.
            let kind = tag_to_kind(challenge.tag);
            let mut any_solved = false;
            for solver in solvers {
                if !solver.can_handle(&kind) {
                    continue;
                }
                if matches!(
                    solver.solve(&kind, self).await,
                    crate::challenge::SolveOutcome::Solved
                ) {
                    any_solved = true;
                }
            }

            if any_solved {
                // Re-fetch after solver ran.
                current_resp = client
                    .request("GET", &current_url, None, &[], RedirectPolicy::Follow(10))
                    .await
                    .map_err(PageError::Net)?;
                self.apply_document_response(&current_resp);
                current_html = current_resp.text();
                current_url = current_resp.url.clone();
                cookies_before = cookie_snapshot(client, &current_url).await;
                continue;
            }

            // Cookie-diff retry: if cookies changed during this iteration,
            // the challenge script may have self-solved.
            if iter + 1 < iterations {
                let cookies_after = cookie_snapshot(client, &current_url).await;
                if cookies_after != cookies_before && !cookies_after.is_empty() {
                    tracing::info!(iter, "cookie delta detected — retrying navigation");
                    current_resp = client
                        .request("GET", &current_url, None, &[], RedirectPolicy::Follow(10))
                        .await
                        .map_err(PageError::Net)?;
                    self.apply_document_response(&current_resp);
                    current_html = current_resp.text();
                    current_url = current_resp.url.clone();
                    cookies_before = cookie_snapshot(client, &current_url).await;
                    continue;
                }
            }

            // Challenge still present, no solver helped, no cookie change.
            break;
        }

        // Load sub-resources (CSS, scripts) after HTML is settled.
        self.load_subresources().await?;
        // `reload_html` clears the body while the challenge loop re-parses the
        // document; restore the final main-document bytes for CDP
        // `Network.getResponseBody`.
        self.last_response_body.clone_from(&current_resp.body);
        self.push_history_entry(self.url.clone(), self.html.clone());

        Ok(())
    }
}
