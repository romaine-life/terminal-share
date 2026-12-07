//! Where snapshots are kept: one JSON document per id, nothing else.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};

use crate::azure::WorkloadIdentity;

/// Why a store call failed.
#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The store doesn't hold the id.
    NotFound,
    /// Anything else, in words for the log.
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::NotFound => f.write_str("snapshot not found"),
            StoreError::Failed(why) => f.write_str(why),
        }
    }
}

/// Holds each snapshot's stored record, as JSON, under its id. Expiry is the server's to
/// judge from the record; the Azure container's lifecycle rule is only the cleanup. Calls may
/// block on the network, so the server makes them off the async threads.
pub trait Store: Send + Sync {
    fn put(&self, id: &str, record: &[u8]) -> Result<(), StoreError>;
    fn get(&self, id: &str) -> Result<Vec<u8>, StoreError>;
}

/// A store in the process's memory, for tests, the image's self-test and running locally.
#[derive(Default)]
pub struct Memory {
    records: Mutex<HashMap<String, Vec<u8>>>,
}

impl Memory {
    pub fn new() -> Memory {
        Memory::default()
    }
}

impl Store for Memory {
    fn put(&self, id: &str, record: &[u8]) -> Result<(), StoreError> {
        self.records
            .lock()
            .unwrap()
            .insert(id.to_string(), record.to_vec());
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Vec<u8>, StoreError> {
        self.records
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(StoreError::NotFound)
    }
}

/// A stored record is the 1 MiB body plus a few fields; anything far past that isn't ours.
const MAX_RECORD: u64 = 4 << 20;
/// The blob service's REST version the calls are written to.
const BLOB_VERSION: &str = "2023-11-03";

/// Azure blob storage over its REST API: each snapshot is the blob `<id>.json` in one
/// container, signed in with the pod's workload identity. The container's lifecycle rule
/// (tofu/storage.tf) deletes blobs 30 days after they were created.
pub struct Blob {
    container_url: String,
    identity: Arc<WorkloadIdentity>,
    client: netclient::Client,
}

impl Blob {
    /// The container `container` at `account_url` (https://<account>.blob.core.windows.net/).
    pub fn new(
        account_url: &str,
        container: &str,
        identity: Arc<WorkloadIdentity>,
        client: netclient::Client,
    ) -> Blob {
        Blob {
            container_url: format!("{}/{container}", account_url.trim_end_matches('/')),
            identity,
            client,
        }
    }

    fn request(&self, method: &str, id: &str) -> Result<netclient::Request, StoreError> {
        let token = self.identity.token().map_err(StoreError::Failed)?;
        let date = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        Ok(
            netclient::Request::new(method, &format!("{}/{id}.json", self.container_url))
                .header("Authorization", &format!("Bearer {token}"))
                .header("x-ms-version", BLOB_VERSION)
                .header("x-ms-date", &date),
        )
    }
}

/// A failed answer in words: the status and the service's error code.
fn failure(op: &str, resp: &netclient::Response) -> StoreError {
    let code = resp.header("x-ms-error-code").unwrap_or("no error code");
    StoreError::Failed(format!("{op}: HTTP {} ({code})", resp.status()))
}

impl Store for Blob {
    /// Creates the blob, and fails rather than replace one that exists.
    fn put(&self, id: &str, record: &[u8]) -> Result<(), StoreError> {
        let req = self
            .request("PUT", id)?
            .header("x-ms-blob-type", "BlockBlob")
            .header("x-ms-blob-content-type", "application/json")
            .header("Content-Type", "application/json")
            .header("If-None-Match", "*")
            .body(record.to_vec());
        let resp = self
            .client
            .send(req)
            .map_err(|e| StoreError::Failed(e.to_string()))?;
        match resp.status() {
            201 => Ok(()),
            _ => Err(failure("put blob", &resp)),
        }
    }

    fn get(&self, id: &str) -> Result<Vec<u8>, StoreError> {
        let resp = self
            .client
            .send(self.request("GET", id)?)
            .map_err(|e| StoreError::Failed(e.to_string()))?;
        match resp.status() {
            200 => {
                let mut body = Vec::new();
                resp.into_body()
                    .take(MAX_RECORD)
                    .read_to_end(&mut body)
                    .map_err(|e| StoreError::Failed(format!("read blob: {e}")))?;
                Ok(body)
            }
            404 if resp.header("x-ms-error-code") == Some("BlobNotFound") => {
                Err(StoreError::NotFound)
            }
            _ => Err(failure("get blob", &resp)),
        }
    }
}

#[cfg(test)]
mod tests;
