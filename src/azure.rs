//! The pod's Azure workload identity: the token the workload identity webhook projects
//! into the pod, exchanged at Entra for an access token to blob storage.

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::Clock;

/// What the tokens are for.
const SCOPE: &str = "https://storage.azure.com/.default";
/// A token is fetched again this long before it expires.
const EARLY: Duration = Duration::from_secs(5 * 60);

/// Exchanges the projected service account token for blob storage tokens, keeping each one
/// until shortly before it expires.
pub struct WorkloadIdentity {
    token_url: String,
    client_id: String,
    token_file: String,
    client: netclient::Client,
    now: Clock,
    cached: Mutex<Option<(String, SystemTime)>>,
}

impl WorkloadIdentity {
    /// The identity the webhook describes: AZURE_CLIENT_ID, AZURE_TENANT_ID,
    /// AZURE_FEDERATED_TOKEN_FILE and AZURE_AUTHORITY_HOST, set on a pod labelled
    /// `azure.workload.identity/use`.
    pub fn from_env(client: netclient::Client, now: Clock) -> Result<WorkloadIdentity, String> {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{name} is not set: the pod has no workload identity"))
        };
        let authority = std::env::var("AZURE_AUTHORITY_HOST")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "https://login.microsoftonline.com/".to_string());
        Ok(WorkloadIdentity::new(
            &authority,
            &var("AZURE_TENANT_ID")?,
            &var("AZURE_CLIENT_ID")?,
            &var("AZURE_FEDERATED_TOKEN_FILE")?,
            client,
            now,
        ))
    }

    pub fn new(
        authority: &str,
        tenant: &str,
        client_id: &str,
        token_file: &str,
        client: netclient::Client,
        now: Clock,
    ) -> WorkloadIdentity {
        WorkloadIdentity {
            token_url: format!(
                "{}/{tenant}/oauth2/v2.0/token",
                authority.trim_end_matches('/')
            ),
            client_id: client_id.to_string(),
            token_file: token_file.to_string(),
            client,
            now,
            cached: Mutex::new(None),
        }
    }

    /// A blob storage access token.
    pub fn token(&self) -> Result<String, String> {
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.now)();
        if let Some((token, expires)) = cached.as_ref()
            && now + EARLY < *expires
        {
            return Ok(token.clone());
        }
        // The kubelet rotates the projected token, so it is read for each exchange.
        let assertion = std::fs::read_to_string(&self.token_file)
            .map_err(|e| format!("workload identity token {}: {e}", self.token_file))?;
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "client_credentials")
            .append_pair("client_id", &self.client_id)
            .append_pair("scope", SCOPE)
            .append_pair(
                "client_assertion_type",
                "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            )
            .append_pair("client_assertion", assertion.trim())
            .finish();
        let req =
            netclient::Request::post(&self.token_url, "application/x-www-form-urlencoded", form)
                .idempotent();
        let resp = self
            .client
            .send(req)
            .map_err(|e| format!("workload identity token: {e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .map_err(|e| format!("workload identity token: {e}"))?;
        #[derive(Deserialize)]
        struct Answer {
            access_token: Option<String>,
            expires_in: Option<u64>,
            error: Option<String>,
        }
        let answer: Answer = serde_json::from_str(&body)
            .map_err(|_| format!("workload identity token: HTTP {status}, not a token answer"))?;
        match (status, answer.access_token) {
            (200, Some(token)) => {
                let expires = now + Duration::from_secs(answer.expires_in.unwrap_or(0));
                *cached = Some((token.clone(), expires));
                Ok(token)
            }
            _ => Err(format!(
                "workload identity token: HTTP {status} ({})",
                answer.error.as_deref().unwrap_or("no error code")
            )),
        }
    }
}
