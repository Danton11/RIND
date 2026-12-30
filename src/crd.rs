use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::update;

#[derive(CustomResource, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "dns.rind.dev",
    version = "v1alpha1",
    kind = "DnsRecord",
    namespaced,
    status = "DnsRecordStatus",
    printcolumn = r#"{"name":"DNS Name","type":"string","jsonPath":".spec.name"}"#,
    printcolumn = r#"{"name":"Type","type":"string","jsonPath":".spec.recordData.type"}"#,
    printcolumn = r#"{"name":"TTL","type":"integer","jsonPath":".spec.ttl"}"#,
    printcolumn = r#"{"name":"Synced","type":"boolean","jsonPath":".status.synced"}"#
)]
pub struct DnsRecordSpec {
    pub name: String,
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    #[serde(default = "default_class")]
    pub class: String,
    #[serde(rename = "recordData")]
    pub record_data: CrdRecordData,
}

fn default_ttl() -> u32 {
    300
}

fn default_class() -> String {
    "IN".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DnsRecordStatus {
    pub synced: bool,
    pub last_synced_at: Option<String>,
    pub error: Option<String>,
}

/// Record data as represented in the CRD spec. Uses an externally-tagged
/// `type` discriminator matching the DNS record type names.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum CrdRecordData {
    A {
        ip: String,
    },
    AAAA {
        ip: String,
    },
    CNAME {
        target: String,
    },
    PTR {
        target: String,
    },
    NS {
        target: String,
    },
    MX {
        preference: u16,
        exchange: String,
    },
    TXT {
        strings: Vec<String>,
    },
    SOA {
        mname: String,
        rname: String,
        serial: u32,
        refresh: u32,
        retry: u32,
        expire: u32,
        minimum: u32,
    },
    SRV {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
}

impl DnsRecordSpec {
    /// Convert a CRD spec + K8s resource name (UUID) into an internal DnsRecord.
    pub fn to_dns_record(&self, id: &str) -> Result<update::DnsRecord, ConversionError> {
        let data = self.record_data.to_internal()?;
        let now = chrono::Utc::now();
        Ok(update::DnsRecord {
            id: id.to_string(),
            name: self.name.clone(),
            ttl: self.ttl,
            class: self.class.clone(),
            data,
            created_at: now,
            updated_at: now,
        })
    }
}

impl CrdRecordData {
    pub fn to_internal(&self) -> Result<update::RecordData, ConversionError> {
        match self {
            CrdRecordData::A { ip } => {
                let addr: Ipv4Addr = ip
                    .parse()
                    .map_err(|_| ConversionError::InvalidField(format!("invalid IPv4: {}", ip)))?;
                Ok(update::RecordData::A { ip: addr })
            }
            CrdRecordData::AAAA { ip } => {
                let addr: Ipv6Addr = ip
                    .parse()
                    .map_err(|_| ConversionError::InvalidField(format!("invalid IPv6: {}", ip)))?;
                Ok(update::RecordData::Aaaa { ip: addr })
            }
            CrdRecordData::CNAME { target } => Ok(update::RecordData::Cname {
                target: target.clone(),
            }),
            CrdRecordData::PTR { target } => Ok(update::RecordData::Ptr {
                target: target.clone(),
            }),
            CrdRecordData::NS { target } => Ok(update::RecordData::Ns {
                target: target.clone(),
            }),
            CrdRecordData::MX {
                preference,
                exchange,
            } => Ok(update::RecordData::Mx {
                preference: *preference,
                exchange: exchange.clone(),
            }),
            CrdRecordData::TXT { strings } => Ok(update::RecordData::Txt {
                strings: strings.clone(),
            }),
            CrdRecordData::SOA {
                mname,
                rname,
                serial,
                refresh,
                retry,
                expire,
                minimum,
            } => Ok(update::RecordData::Soa {
                mname: mname.clone(),
                rname: rname.clone(),
                serial: *serial,
                refresh: *refresh,
                retry: *retry,
                expire: *expire,
                minimum: *minimum,
            }),
            CrdRecordData::SRV {
                priority,
                weight,
                port,
                target,
            } => Ok(update::RecordData::Srv {
                priority: *priority,
                weight: *weight,
                port: *port,
                target: target.clone(),
            }),
        }
    }

    pub fn from_internal(data: &update::RecordData) -> Self {
        match data {
            update::RecordData::A { ip } => CrdRecordData::A { ip: ip.to_string() },
            update::RecordData::Aaaa { ip } => CrdRecordData::AAAA { ip: ip.to_string() },
            update::RecordData::Cname { target } => CrdRecordData::CNAME {
                target: target.clone(),
            },
            update::RecordData::Ptr { target } => CrdRecordData::PTR {
                target: target.clone(),
            },
            update::RecordData::Ns { target } => CrdRecordData::NS {
                target: target.clone(),
            },
            update::RecordData::Mx {
                preference,
                exchange,
            } => CrdRecordData::MX {
                preference: *preference,
                exchange: exchange.clone(),
            },
            update::RecordData::Txt { strings } => CrdRecordData::TXT {
                strings: strings.clone(),
            },
            update::RecordData::Soa {
                mname,
                rname,
                serial,
                refresh,
                retry,
                expire,
                minimum,
            } => CrdRecordData::SOA {
                mname: mname.clone(),
                rname: rname.clone(),
                serial: *serial,
                refresh: *refresh,
                retry: *retry,
                expire: *expire,
                minimum: *minimum,
            },
            update::RecordData::Srv {
                priority,
                weight,
                port,
                target,
            } => CrdRecordData::SRV {
                priority: *priority,
                weight: *weight,
                port: *port,
                target: target.clone(),
            },
        }
    }
}

impl DnsRecordSpec {
    pub fn from_dns_record(record: &update::DnsRecord) -> Self {
        Self {
            name: record.name.clone(),
            ttl: record.ttl,
            class: record.class.clone(),
            record_data: CrdRecordData::from_internal(&record.data),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConversionError {
    #[error("invalid field: {0}")]
    InvalidField(String),
}

use kube::api::{Api, DeleteParams, ObjectMeta, PatchParams, PostParams};
use kube::Client;

/// Build a W3C `traceparent` header value from the currently-active OTel
/// span. Format: `00-<trace_id (32 hex)>-<span_id (16 hex)>-<flags (2 hex)>`
/// — see https://www.w3.org/TR/trace-context/. Returns `None` when no
/// active trace exists (otel feature off, or no instrumented call frame on
/// the stack).
///
/// Stamped into a CRD annotation by the REST write path so the watcher
/// can reconstruct the full `SpanContext` and add an OpenTelemetry `Link`
/// to its own span — Grafana follows the link automatically.
pub fn current_traceparent() -> Option<String> {
    #[cfg(feature = "otel")]
    {
        use opentelemetry::trace::TraceContextExt;
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        let ctx = tracing::Span::current().context();
        let span_ref = ctx.span();
        let sc = span_ref.span_context();
        if !sc.is_valid() {
            return None;
        }
        Some(format!(
            "00-{}-{}-{:02x}",
            sc.trace_id(),
            sc.span_id(),
            sc.trace_flags().to_u8()
        ))
    }
    #[cfg(not(feature = "otel"))]
    None
}

/// Parse a W3C `traceparent` header value into an OpenTelemetry
/// `SpanContext`. Validates the four canonical fields; rejects anything
/// else. Returns `None` if the input doesn't parse — callers treat that as
/// "no upstream span" rather than logging the malformed value.
#[cfg(feature = "otel")]
pub fn parse_traceparent(value: &str) -> Option<opentelemetry::trace::SpanContext> {
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 4 || parts[0] != "00" {
        return None;
    }
    let trace_id = TraceId::from_hex(parts[1]).ok()?;
    let span_id = SpanId::from_hex(parts[2]).ok()?;
    let flags = u8::from_str_radix(parts[3], 16).ok()?;
    Some(SpanContext::new(
        trace_id,
        span_id,
        TraceFlags::new(flags),
        // The trace originated in another span on this same process, but
        // from the watcher's perspective it was carried in via a CRD
        // annotation — that's the textbook "remote" case for Link.
        true,
        TraceState::default(),
    ))
}

/// Proxies REST API writes to the K8s API. Cross-record conflict checks
/// (CNAME-over-A, RRSet duplicates) run against the local LMDB cache
/// before patching K8s, so the kubernetes write path returns the same 4xx
/// codes as the standalone path. There's a TOCTOU window between pods
/// because the local cache lags etcd by the watcher's propagation delay —
/// closing that cluster-wide would need a validating admission webhook.
#[derive(Clone)]
pub struct KubeWriteClient {
    api: Api<DnsRecord>,
    store: std::sync::Arc<crate::storage::LmdbStore>,
}

#[derive(Debug, thiserror::Error)]
pub enum KubeWriteError {
    #[error("kubernetes API error: {0}")]
    Kube(#[from] kube::Error),
    #[error("conversion error: {0}")]
    Conversion(#[from] ConversionError),
    #[error("validation error: {0}")]
    Validation(#[from] update::ValidationError),
    #[error("record error: {0}")]
    Record(#[from] update::RecordError),
}

impl KubeWriteError {
    /// HTTP status for this error. Validation / conversion / record errors
    /// surface as 4xx (matching the standalone path); kube transport errors
    /// stay 500.
    pub fn to_status_code(&self) -> u16 {
        match self {
            KubeWriteError::Validation(_) | KubeWriteError::Conversion(_) => 400,
            KubeWriteError::Record(e) => e.to_status_code(),
            KubeWriteError::Kube(_) => 500,
        }
    }
}

impl KubeWriteClient {
    pub fn new(
        client: Client,
        namespace: &str,
        store: std::sync::Arc<crate::storage::LmdbStore>,
    ) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
            store,
        }
    }

    /// Create a DnsRecord CRD object. Returns the internal DnsRecord
    /// representation immediately from the K8s API response.
    pub async fn create(
        &self,
        req: &update::CreateRecordRequest,
    ) -> Result<update::DnsRecord, KubeWriteError> {
        let ttl = req.ttl.unwrap_or(300);
        let class = req.class.clone().unwrap_or_else(|| "IN".to_string());

        let temp_record = update::DnsRecord::new(req.name.clone(), ttl, class, req.data.clone());
        update::validate_against_store(&self.store, &temp_record, None)?;

        let resource_name = &temp_record.id;
        let spec = DnsRecordSpec::from_dns_record(&temp_record);

        let annotations = current_traceparent()
            .map(|tp| std::collections::BTreeMap::from([("rind.dev/traceparent".to_string(), tp)]));

        let cr = DnsRecord {
            metadata: ObjectMeta {
                name: Some(resource_name.clone()),
                labels: Some(std::collections::BTreeMap::from([
                    ("dns.rind.dev/record-name".to_string(), req.name.clone()),
                    (
                        "dns.rind.dev/record-type".to_string(),
                        req.data.type_name().to_string(),
                    ),
                ])),
                annotations,
                ..Default::default()
            },
            spec,
            status: None,
        };

        let result = self.api.create(&PostParams::default(), &cr).await?;
        let id = result.metadata.name.unwrap_or_default();
        Ok(result.spec.to_dns_record(&id)?)
    }

    /// Update (patch) an existing DnsRecord CRD object.
    #[tracing::instrument(name = "k8s.update_record", skip(self, req), fields(record_id = %id))]
    pub async fn update(
        &self,
        id: &str,
        req: &update::UpdateRecordRequest,
    ) -> Result<update::DnsRecord, KubeWriteError> {
        let existing = self.api.get(id).await?;
        let mut spec = existing.spec;

        if let Some(ref name) = req.name {
            spec.name = name.clone();
        }
        if let Some(ttl) = req.ttl {
            spec.ttl = ttl;
        }
        if let Some(ref class) = req.class {
            spec.class = class.clone();
        }
        if let Some(ref data) = req.data {
            spec.record_data = CrdRecordData::from_internal(data);
        }

        let temp = spec.to_dns_record(id)?;
        update::validate_against_store(&self.store, &temp, Some(id))?;

        let patch = if let Some(tp) = current_traceparent() {
            serde_json::json!({
                "metadata": { "annotations": { "rind.dev/traceparent": tp } },
                "spec": spec
            })
        } else {
            serde_json::json!({ "spec": spec })
        };
        let result = self
            .api
            .patch(
                id,
                &PatchParams::apply("rind-api"),
                &kube::api::Patch::Merge(&patch),
            )
            .await?;
        let result_id = result.metadata.name.unwrap_or_default();
        Ok(result.spec.to_dns_record(&result_id)?)
    }

    /// Delete a DnsRecord CRD object.
    pub async fn delete(&self, id: &str) -> Result<(), KubeWriteError> {
        self.api.delete(id, &DeleteParams::default()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn test_a_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "example.com".to_string(),
            300,
            "IN".to_string(),
            update::RecordData::A {
                ip: Ipv4Addr::new(10, 0, 1, 50),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.name, internal.name);
        assert_eq!(converted.ttl, internal.ttl);
        assert_eq!(converted.class, internal.class);
        assert_eq!(converted.data, internal.data);
        assert_eq!(converted.id, internal.id);
    }

    #[test]
    fn test_aaaa_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "v6.example.com".to_string(),
            600,
            "IN".to_string(),
            update::RecordData::Aaaa {
                ip: Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_cname_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "www.example.com".to_string(),
            3600,
            "IN".to_string(),
            update::RecordData::Cname {
                target: "example.com".to_string(),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_mx_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "example.com".to_string(),
            3600,
            "IN".to_string(),
            update::RecordData::Mx {
                preference: 10,
                exchange: "mail.example.com".to_string(),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_txt_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "example.com".to_string(),
            300,
            "IN".to_string(),
            update::RecordData::Txt {
                strings: vec!["v=spf1 include:example.com ~all".to_string()],
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_ns_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "example.com".to_string(),
            86400,
            "IN".to_string(),
            update::RecordData::Ns {
                target: "ns1.example.com".to_string(),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_ptr_record_roundtrip() {
        let internal = update::DnsRecord::new(
            "50.1.0.10.in-addr.arpa".to_string(),
            300,
            "IN".to_string(),
            update::RecordData::Ptr {
                target: "host.example.com".to_string(),
            },
        );

        let spec = DnsRecordSpec::from_dns_record(&internal);
        let converted = spec.to_dns_record(&internal.id).unwrap();

        assert_eq!(converted.data, internal.data);
    }

    #[test]
    fn test_invalid_ipv4_conversion() {
        let crd_data = CrdRecordData::A {
            ip: "not.an.ip".to_string(),
        };
        let result = crd_data.to_internal();
        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_ipv6_conversion() {
        let crd_data = CrdRecordData::AAAA {
            ip: "not-ipv6".to_string(),
        };
        let result = crd_data.to_internal();
        assert!(result.is_err());
    }

    #[test]
    fn test_default_ttl_and_class() {
        let spec = DnsRecordSpec {
            name: "test.com".to_string(),
            ttl: default_ttl(),
            class: default_class(),
            record_data: CrdRecordData::A {
                ip: "1.2.3.4".to_string(),
            },
        };

        assert_eq!(spec.ttl, 300);
        assert_eq!(spec.class, "IN");
    }

    #[test]
    fn test_crd_record_data_json_serialization() {
        let data = CrdRecordData::A {
            ip: "10.0.0.1".to_string(),
        };
        let json = serde_json::to_value(&data).unwrap();
        assert_eq!(json["type"], "A");
        assert_eq!(json["ip"], "10.0.0.1");

        let deserialized: CrdRecordData = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized, data);
    }

    #[cfg(feature = "otel")]
    #[test]
    fn parse_traceparent_round_trips_a_well_formed_w3c_header() {
        let header = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let sc = parse_traceparent(header).expect("valid traceparent");
        assert_eq!(
            sc.trace_id().to_string(),
            "4bf92f3577b34da6a3ce929d0e0e4736"
        );
        assert_eq!(sc.span_id().to_string(), "00f067aa0ba902b7");
        assert_eq!(sc.trace_flags().to_u8(), 0x01);
        assert!(
            sc.is_remote(),
            "watcher always treats parsed contexts as remote"
        );
    }

    #[cfg(feature = "otel")]
    #[test]
    fn parse_traceparent_rejects_malformed_input() {
        // Wrong version
        assert!(
            parse_traceparent("ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_none()
        );
        // Wrong segment count
        assert!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7").is_none()
        );
        // Non-hex
        assert!(parse_traceparent("00-not-hex-data-00f067aa0ba902b7-01").is_none());
        // Empty
        assert!(parse_traceparent("").is_none());
    }
}
