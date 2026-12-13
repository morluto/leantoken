use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::receipt::StoredReceipt;
use rmcp::model::Resource;

const CONTEXTS_URI: &str = "leantoken://contexts/v1";
const CONTEXTS_MEDIA_TYPE: &str = "application/vnd.leantoken.repository-contexts+json;version=1";
pub(in crate::mcp) const CONTEXTS_CONFIGURATION_WAIT: Duration = Duration::from_millis(250);
const CONTEXTS_RETRY_AFTER_MS: u64 = 100;

pub(in crate::mcp) fn contexts_resource() -> Resource {
    Resource::new(CONTEXTS_URI, "repository_contexts")
        .with_title("LeanToken repository contexts")
        .with_description("Approved repository aliases and their current readiness")
        .with_mime_type(CONTEXTS_MEDIA_TYPE)
}

fn context_entry(name: String, handle: McpServices) -> serde_json::Value {
    use serde_json::json;
    match handle.get() {
        McpServiceState::Starting(_) => json!({"name": name, "readiness": "starting"}),
        McpServiceState::Failed { failure, .. } => json!({
            "name": name, "readiness": "failed", "failure_reason": failure.reason,
        }),
        McpServiceState::Ready { services, .. } => {
            let scope = services.config().index_scope();
            let mut entry = json!({
                "name": name,
                "readiness": "ready",
                "repository_id": services.repository_id(),
                "index_scope": if scope.is_full() { "full" } else { "scoped" },
            });
            if let Some(digest) = scope.digest() {
                entry["index_scope_digest"] = digest.into();
            }
            entry
        }
    }
}

fn resource_response(
    content: ResourceContents,
    protocol: Option<ProtocolVersion>,
) -> ReadResourceResponse {
    let mut result = ReadResourceResult::new(vec![content]);
    if crate::tokens::supports_mcp_private_resource_metadata(protocol.as_ref()) {
        result = result.with_ttl_ms(0).with_cache_scope(CacheScope::Private);
    }
    ReadResourceResponse::Complete(result)
}

pub(in crate::mcp) const RECEIPT_RESOURCE_MEDIA_TYPE: &str =
    "application/vnd.leantoken.retrieval-receipt+json;version=1";
pub(in crate::mcp) const RECEIPT_RESOURCE_TEMPLATE: &str = "leantoken://receipt/v1/{receipt_id}";
const RECEIPT_RESOURCE_PREFIX: &str = "leantoken://receipt/v1/";

#[derive(Serialize)]
struct ReceiptResource<'a> {
    schema_version: u8,
    kind: &'static str,
    uri: &'a str,
    receipt_id: &'a str,
    repository_id: &'a str,
    repository_identity: &'a str,
    repository_generation: u64,
    created_unix_millis: i64,
    expires_unix_millis: i64,
    evidence_count: usize,
    evidence: Vec<ReceiptResourceEvidence<'a>>,
    complete: bool,
    source_free: bool,
}

#[derive(Serialize)]
struct ReceiptResourceEvidence<'a> {
    path: &'a str,
    start_line: usize,
    end_line: usize,
    content_hash: &'a str,
    exact_only: bool,
}

pub(crate) fn receipt_uri(receipt_id: &str) -> String {
    format!("{RECEIPT_RESOURCE_PREFIX}{receipt_id}")
}

fn parse_receipt_uri(uri: &str) -> Option<&str> {
    let receipt_id = uri.strip_prefix(RECEIPT_RESOURCE_PREFIX)?;
    if receipt_id.len() != crate::receipt::RECEIPT_ID_RESPONSE_RESERVE.len()
        || !receipt_id.starts_with('r')
        || !receipt_id[1..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(receipt_id)
}

fn now_unix_millis() -> Result<i64, ErrorData> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ErrorData::internal_error("system clock precedes the Unix epoch", None))?
        .as_millis();
    i64::try_from(millis)
        .map_err(|_| ErrorData::internal_error("system clock exceeds supported range", None))
}

fn resource_not_found(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(
        "retrieval receipt resource not found",
        Some(serde_json::json!({"uri": uri})),
    )
}

fn resource_value<'a>(
    receipt: &'a StoredReceipt,
    repository_id: &'a str,
    uri: &'a str,
) -> ReceiptResource<'a> {
    ReceiptResource {
        schema_version: 1,
        kind: "retrieval_receipt",
        uri,
        receipt_id: &receipt.receipt_id,
        repository_id,
        repository_identity: &receipt.repository_identity,
        repository_generation: receipt.repository_generation,
        created_unix_millis: receipt.created_unix_millis,
        expires_unix_millis: receipt.expires_unix_millis,
        evidence_count: receipt.evidence.len(),
        evidence: receipt
            .evidence
            .iter()
            .map(|evidence| ReceiptResourceEvidence {
                path: &evidence.path,
                start_line: evidence.start_line,
                end_line: evidence.end_line,
                content_hash: &evidence.content_hash,
                exact_only: evidence.exact_only(),
            })
            .collect(),
        complete: receipt.complete,
        source_free: true,
    }
}

impl LeanTokenMcp {
    pub(in crate::mcp) fn list_static_resources(
        &self,
        protocol: Option<ProtocolVersion>,
    ) -> ListResourcesResult {
        let result = ListResourcesResult::with_all_items(vec![contexts_resource()]);
        if crate::tokens::supports_mcp_private_resource_metadata(protocol.as_ref()) {
            result.with_ttl_ms(0).with_cache_scope(CacheScope::Private)
        } else {
            result
        }
    }

    pub(in crate::mcp) fn list_receipt_resource_templates(
        &self,
        protocol: Option<ProtocolVersion>,
    ) -> ListResourceTemplatesResult {
        let template = ResourceTemplate::new(RECEIPT_RESOURCE_TEMPLATE, "retrieval_receipt")
            .with_title("LeanToken retrieval receipt")
            .with_description("Read a receipt URI returned by a LeanToken retrieval tool")
            .with_mime_type(RECEIPT_RESOURCE_MEDIA_TYPE);
        let result = ListResourceTemplatesResult::with_all_items(vec![template]);
        if crate::tokens::supports_mcp_private_resource_metadata(protocol.as_ref()) {
            result.with_ttl_ms(0).with_cache_scope(CacheScope::Private)
        } else {
            result
        }
    }

    /// Inspect registered contexts without activating them or opening receipt storage.
    pub(in crate::mcp) async fn read_mcp_resource(
        &self,
        uri: String,
        protocol: Option<ProtocolVersion>,
        cancellation: CancellationToken,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if uri != CONTEXTS_URI {
            return self.read_receipt_resource(uri, protocol).await;
        }
        let snapshot = match self.contexts.snapshot() {
            ContextCatalogSnapshot::Ready(contexts) => ContextCatalogSnapshot::Ready(contexts),
            ContextCatalogSnapshot::Pending if self.services.is_protocol_initialized() => {
                let deadline = tokio::time::Instant::now() + CONTEXTS_CONFIGURATION_WAIT;
                self.contexts
                    .wait_for_configuration(cancellation, deadline)
                    .await
                    .map_err(into_mcp_error)?
            }
            ContextCatalogSnapshot::Pending => ContextCatalogSnapshot::Pending,
        };
        let document = match snapshot {
            ContextCatalogSnapshot::Pending => serde_json::json!({
                "schema_version": 1,
                "kind": "repository_contexts",
                "uri": CONTEXTS_URI,
                "status": "retryable",
                "reason": "configuration_pending",
                "message": "approved repository contexts are still loading; retry reading leantoken://contexts/v1 shortly",
                "retry_after_ms": CONTEXTS_RETRY_AFTER_MS,
                "source_free": true,
            }),
            ContextCatalogSnapshot::Ready(contexts) => {
                let contexts = contexts
                    .into_iter()
                    .map(|(name, handle)| context_entry(name, handle))
                    .collect::<Vec<_>>();
                serde_json::json!({
                    "schema_version": 1,
                    "kind": "repository_contexts",
                    "uri": CONTEXTS_URI,
                    "contexts": contexts,
                    "source_free": true,
                })
            }
        };
        let content =
            ResourceContents::text(document.to_string(), uri).with_mime_type(CONTEXTS_MEDIA_TYPE);
        Ok(resource_response(content, protocol))
    }

    pub(in crate::mcp) async fn read_receipt_resource(
        &self,
        uri: String,
        protocol: Option<ProtocolVersion>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let receipt_id = parse_receipt_uri(&uri)
            .ok_or_else(|| resource_not_found(&uri))?
            .to_owned();
        let _admission = self.resource_read_admission.try_admit().map_err(|_| {
            ErrorData::internal_error(
                "receipt resource capacity is exhausted; retry shortly",
                Some(serde_json::json!({
                    "category": "retrieval_capacity_exhausted",
                    "retry_after_ms": 500,
                })),
            )
        })?;
        let now = now_unix_millis()?;
        let mut last_error = None;
        let mut found = None;
        let mut contexts = self.contexts.all();
        // Prefer the primary without waiting for an alphabetically earlier,
        // dormant context. Snapshot readiness before any activation request.
        contexts.sort_by_key(|(name, _)| name.as_str() != "default");
        let contexts = contexts
            .into_iter()
            .map(|(_, services)| {
                let state = services.get();
                (services, state)
            })
            .collect::<Vec<_>>();
        let cancellation = CancellationToken::new();
        let deadline = tokio::time::Instant::now() + INITIAL_INDEX_WAIT;
        'lookup: for wait_for_startup in [false, true] {
            // A ready hit needs no new repository runtime. Only a ready miss
            // activates the bounded starting set, sharing the original deadline.
            if wait_for_startup {
                for (services, initial) in &contexts {
                    if matches!(initial, McpServiceState::Starting(_))
                        && matches!(services.get(), McpServiceState::Starting(_))
                    {
                        let _ = services.request_activation();
                    }
                }
            }
            for (mcp_services, initial) in &contexts {
                let state = match (wait_for_startup, initial) {
                    (false, McpServiceState::Ready { .. }) => initial.clone(),
                    (true, McpServiceState::Starting(_)) => {
                        match mcp_services
                            .wait_for_services(initial.clone(), cancellation.clone(), deadline)
                            .await
                        {
                            Ok(state) => state,
                            Err(error) => {
                                tracing::debug!(%error, "approved repository context unavailable for receipt lookup");
                                continue;
                            }
                        }
                    }
                    _ => continue,
                };
                let services = match state {
                    McpServiceState::Ready { services, .. } => services,
                    _ => continue,
                };
                let repository_id = services.repository_id();
                let candidate = tokio::task::spawn_blocking({
                    let services = Arc::clone(&services);
                    let receipt_id = receipt_id.clone();
                    move || services.read_stored_receipt(&receipt_id, now)
                })
                .await
                .map_err(|error| {
                    tracing::error!(%error, "receipt resource read task failed");
                    ErrorData::internal_error("retrieval receipt read failed", None)
                })?;
                match candidate {
                    Ok(receipt) => {
                        found = Some((repository_id, receipt));
                        break 'lookup;
                    }
                    Err(crate::Error::UnknownReceipt(_)) => {}
                    Err(other) => {
                        tracing::error!(%other, "receipt resource read failed");
                        // Continue checking remaining contexts; a storage error in
                        // one repository should not hide a valid receipt in another.
                        last_error = Some(other);
                    }
                }
            }
        }
        let (repository_id, receipt) = found.ok_or_else(|| match last_error {
            Some(_) => ErrorData::internal_error("retrieval receipt read failed", None),
            None => resource_not_found(&uri),
        })?;
        let text = serde_json::to_string(&resource_value(&receipt, &repository_id, &uri)).map_err(
            |error| {
                tracing::error!(%error, "receipt resource serialization failed");
                ErrorData::internal_error("retrieval receipt serialization failed", None)
            },
        )?;
        let content = ResourceContents::text(text, uri).with_mime_type(RECEIPT_RESOURCE_MEDIA_TYPE);
        Ok(resource_response(content, protocol))
    }
}
