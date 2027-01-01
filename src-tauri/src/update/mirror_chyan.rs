//! Mirror酱 `/latest` client.
//!
//! Two phases, mirroring MaaFwApp's `MirrorChyanUpdate.kt`: the check is always
//! anonymous (no CDK, so CDK problems can never surface at check time), and the
//! CDK only rides on the resolve call that returns the download URL. Business
//! codes in the response body take precedence over the HTTP status.

use serde::Deserialize;

use super::http::UpdateHttpClient;
use super::{UpdateError, UpdateFailure};

pub const MIRRORCHYAN_API_BASE: &str = "https://mirrorchyan.com/api/resources";

/// A `/latest` response payload. `url`/`sha256` are only populated by resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRelease {
    pub version: String,
    pub note: Option<String>,
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub expires_at_seconds: Option<i64>,
}

/// Trims a metadata `mirrorchyan_rid`; `None` when nothing usable remains.
pub fn normalize_rid(raw: &str) -> Option<String> {
    let rid = raw.trim();
    (!rid.is_empty()).then(|| rid.to_string())
}

/// The anonymous availability check: version and release note only.
pub async fn check(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
) -> Result<MirrorRelease, UpdateError> {
    latest(client, rid, channel, current_version, None).await
}

/// A best-effort anonymous lookup for another source. Unlike [`check`], every
/// failure (including an unknown resource) means "no pinned version".
pub async fn precheck(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
) -> Option<MirrorRelease> {
    let rid = normalize_rid(rid)?;
    check(client, &rid, channel, current_version).await.ok()
}

/// The resolve step: sends the CDK and demands a download URL plus digest.
pub async fn resolve(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
    cdk: &str,
) -> Result<MirrorRelease, UpdateError> {
    resolve_observed(client, rid, channel, current_version, cdk)
        .await
        .0
}

pub async fn validate_credential(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    cdk: &str,
) -> Result<Option<i64>, UpdateFailure> {
    if cdk.trim().is_empty() {
        return Err(UpdateFailure::CdkRequired);
    }
    latest_data(client, rid, channel, "", Some(cdk.trim()))
        .await
        .map(|data| data.cdk_expired_time)
        .map_err(|error| error.failure)
}

pub async fn resolve_observed(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
    cdk: &str,
) -> (
    Result<MirrorRelease, UpdateError>,
    Result<Option<i64>, UpdateFailure>,
) {
    if cdk.trim().is_empty() {
        return (
            Err(UpdateError::new(
                UpdateFailure::CdkRequired,
                "a MirrorChyan CDK is required",
            )),
            Err(UpdateFailure::CdkRequired),
        );
    }
    let data = match latest_data(client, rid, channel, current_version, Some(cdk.trim())).await {
        Ok(data) => data,
        Err(error) => {
            let failure = error.failure;
            return (Err(error), Err(failure));
        }
    };
    let observation = Ok(data.cdk_expired_time);
    let result = release_from_data(data).and_then(|release| {
        if release.url.is_none() {
            return Err(UpdateError::new(
                UpdateFailure::InvalidResponse,
                "the resolve response carried no download URL",
            ));
        }
        if release.sha256.is_none() {
            return Err(UpdateError::new(
                UpdateFailure::InvalidDigest,
                "the resolve response carried no sha256 digest",
            ));
        }
        Ok(release)
    });
    (result, observation)
}

async fn latest(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
    cdk: Option<&str>,
) -> Result<MirrorRelease, UpdateError> {
    release_from_data(latest_data(client, rid, channel, current_version, cdk).await?)
}

fn mirror_arch(arch: &str) -> Result<&'static str, UpdateError> {
    match arch {
        "aarch64" => Ok("arm64"),
        "x86_64" => Ok("amd64"),
        _ => Err(UpdateError::new(
            UpdateFailure::Internal,
            "unsupported arch",
        )),
    }
}

async fn latest_data(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
    cdk: Option<&str>,
) -> Result<MirrorData, UpdateError> {
    latest_data_for_arch(
        client,
        rid,
        channel,
        current_version,
        cdk,
        std::env::consts::ARCH,
    )
    .await
}

async fn latest_data_for_arch(
    client: &dyn UpdateHttpClient,
    rid: &str,
    channel: &str,
    current_version: &str,
    cdk: Option<&str>,
    arch: &str,
) -> Result<MirrorData, UpdateError> {
    let mut url =
        url::Url::parse(&format!("{MIRRORCHYAN_API_BASE}/{rid}/latest")).map_err(|error| {
            UpdateError::new(
                UpdateFailure::Internal,
                format!("the MirrorChyan resource id is unusable: {error}"),
            )
        })?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("channel", channel);
        query.append_pair("current_version", current_version);
        query.append_pair("os", "android");
        query.append_pair("arch", mirror_arch(arch)?);
        // MirrorChyan identifies integrations by the plain application name.
        query.append_pair("user_agent", crate::version::APP_NAME);
        if let Some(cdk) = cdk {
            query.append_pair("cdk", cdk);
        }
    }

    let response = client
        .get(url.as_str(), &[])
        .await
        .map_err(|_| UpdateError::network("MirrorChyan request failed"))?;
    let envelope = match serde_json::from_slice::<MirrorEnvelope>(&response.body) {
        Ok(envelope) => envelope,
        Err(error) => {
            // A non-200 without a parsable business body is a transport problem.
            if response.status != 200 {
                return Err(UpdateError::network(format!(
                    "MirrorChyan returned HTTP {}: {error}",
                    response.status
                )));
            }
            return Err(UpdateError::new(
                UpdateFailure::InvalidResponse,
                format!("MirrorChyan returned an unparsable body: {error}"),
            ));
        }
    };
    if envelope.code != 0 {
        let failure = business_failure(envelope.code);
        // Known codes surface the upstream message verbatim; unknown codes
        // carry their number so a new business code stays diagnosable.
        let detail = match (failure, envelope.message) {
            (Some(_), Some(message)) => message,
            (_, Some(message)) => format!(
                "MirrorChyan answered with unknown business code {}: {message}",
                envelope.code
            ),
            (_, None) => {
                format!("MirrorChyan answered with business code {}", envelope.code)
            }
        };
        return Err(UpdateError::new(
            failure.unwrap_or(UpdateFailure::InvalidResponse),
            detail,
        ));
    }
    let data = envelope.data.ok_or_else(|| {
        UpdateError::new(
            UpdateFailure::InvalidResponse,
            "MirrorChyan returned no data",
        )
    })?;
    Ok(data)
}

fn release_from_data(data: MirrorData) -> Result<MirrorRelease, UpdateError> {
    let version = data
        .version_name
        .filter(|version| !version.trim().is_empty())
        .ok_or_else(|| {
            UpdateError::new(
                UpdateFailure::InvalidResponse,
                "MirrorChyan returned no version name",
            )
        })?;
    Ok(MirrorRelease {
        version,
        note: data.release_note.filter(|note| !note.trim().is_empty()),
        url: data.url.filter(|url| !url.trim().is_empty()),
        sha256: data.sha256.filter(|digest| !digest.trim().is_empty()),
        size: data.size,
        expires_at_seconds: data.cdk_expired_time,
    })
}

/// Body business codes win over HTTP statuses; 7001-7005 are CDK problems
/// (only reachable via resolve), 8001-8004 are resource problems.
fn business_failure(code: i64) -> Option<UpdateFailure> {
    Some(match code {
        7001 => UpdateFailure::CdkExpired,
        7002 => UpdateFailure::CdkInvalid,
        7003 => UpdateFailure::CdkQuotaExceeded,
        7004 => UpdateFailure::CdkMismatch,
        7005 => UpdateFailure::CdkDisabled,
        8001 => UpdateFailure::ResourceNotFound,
        8002..=8004 => UpdateFailure::ResourceUnavailable,
        _ => return None,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MirrorEnvelope {
    code: i64,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Option<MirrorData>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct MirrorData {
    #[serde(default, alias = "versionName")]
    version_name: Option<String>,
    #[serde(default, alias = "releaseNote")]
    release_note: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, alias = "sha256")]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default, alias = "cdkExpiredTime")]
    cdk_expired_time: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::super::http::testing::StubClient;
    use super::*;

    fn envelope_json(code: i64, message: &str, data: &str) -> String {
        format!(r#"{{"code": {code}, "message": "{message}", "data": {data}}}"#)
    }

    #[test]
    fn mirror_arch_maps_supported_abis_and_rejects_unknown_architectures() {
        assert_eq!(mirror_arch("aarch64").unwrap(), "arm64");
        assert_eq!(mirror_arch("x86_64").unwrap(), "amd64");
        assert!(mirror_arch("arm").is_err());
    }

    #[tokio::test]
    async fn latest_data_sends_the_expected_arch_for_each_abi() {
        for (arch, expected) in [("aarch64", "arm64"), ("x86_64", "amd64")] {
            let client = StubClient::new().with_body(
                "latest",
                200,
                envelope_json(0, "success", r#"{"version_name": "1.2.3"}"#),
            );
            latest_data_for_arch(&client, "m9a", "stable", "1.0.0", None, arch)
                .await
                .unwrap();

            let requested = client.requested_urls();
            assert_eq!(requested.len(), 1);
            let url = url::Url::parse(&requested[0]).unwrap();
            let actual: Vec<_> = url
                .query_pairs()
                .filter(|(key, _)| key == "arch")
                .map(|(_, value)| value)
                .collect();
            assert_eq!(actual.len(), 1);
            assert_eq!(actual[0].as_ref(), expected);
        }
    }

    #[tokio::test]
    async fn check_is_anonymous_and_carries_the_expected_query() {
        let client = StubClient::new().with_body(
            "latest",
            200,
            envelope_json(0, "success", r#"{"version_name": "1.2.3"}"#),
        );
        let release = check(&client, "m9a", "stable", "1.0.0").await.unwrap();

        assert_eq!(release.version, "1.2.3");
        assert!(release.url.is_none());
        let requested = client.requested_urls();
        assert_eq!(requested.len(), 1);
        let url = &requested[0];
        assert!(url.contains("/resources/m9a/latest"));
        assert!(url.contains("channel=stable"));
        assert!(url.contains("current_version=1.0.0"));
        assert!(url.contains("os=android"));
        let expected_arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        };
        assert!(url.contains(&format!("arch={expected_arch}")));
        assert!(url.contains("user_agent=MaaTauriAndroid"));
        assert!(!url.contains("user_agent=MaaTauriAndroid%2F"));
        assert!(!url.contains("cdk"));
    }

    #[tokio::test]
    async fn resolve_requires_a_cdk_without_touching_the_network() {
        let client = StubClient::new();
        let error = resolve(&client, "m9a", "stable", "1.0.0", "  ")
            .await
            .unwrap_err();
        assert_eq!(error.failure, UpdateFailure::CdkRequired);
        assert!(client.requested_urls().is_empty());
    }

    #[tokio::test]
    async fn resolve_returns_url_and_digest_and_sends_the_cdk() {
        let client = StubClient::new().with_body(
            "latest",
            200,
            envelope_json(
                0,
                "success",
                r#"{"version_name": "1.2.3", "url": "https://cdn.example.com/app.apk", "sha256": "abc", "size": 12}"#,
            ),
        );
        let release = resolve(&client, "m9a", "beta", "1.0.0", "secret-cdk")
            .await
            .unwrap();

        assert_eq!(
            release.url.as_deref(),
            Some("https://cdn.example.com/app.apk")
        );
        assert_eq!(release.sha256.as_deref(), Some("abc"));
        assert_eq!(release.size, Some(12));
        assert!(client.requested_urls()[0].contains("cdk=secret-cdk"));
        assert!(client.requested_urls()[0].contains("channel=beta"));
    }

    #[tokio::test]
    async fn business_codes_win_over_http_statuses() {
        // 404 + business code 8001 means "resource does not exist", not a
        // generic network problem.
        let client = StubClient::new().with_body(
            "latest",
            404,
            envelope_json(8001, "resource not found", "null"),
        );
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::ResourceNotFound);
        assert_eq!(error.detail, "resource not found");

        let client =
            StubClient::new().with_body("latest", 200, envelope_json(7001, "cdk expired", "null"));
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::CdkExpired);
    }

    #[tokio::test]
    async fn unparsable_bodies_follow_the_http_status() {
        let client = StubClient::new().with_body("latest", 502, b"<html>".to_vec());
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::Network);

        let client = StubClient::new().with_body("latest", 200, b"<html>".to_vec());
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::InvalidResponse);
    }

    #[tokio::test]
    async fn unknown_nonzero_codes_fall_back_to_invalid_response() {
        let client =
            StubClient::new().with_body("latest", 200, envelope_json(9999, "mystery", "null"));
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::InvalidResponse);
        assert!(error.detail.contains("9999"));
    }

    #[tokio::test]
    async fn snake_case_and_camel_case_payloads_both_parse() {
        for data in [
            r#"{"version_name": "2.0.0", "release_note": "note", "sha256": "d"}"#,
            r#"{"versionName": "2.0.0", "releaseNote": "note", "sha256": "d"}"#,
        ] {
            let client =
                StubClient::new().with_body("latest", 200, envelope_json(0, "success", data));
            let release = check(&client, "m9a", "stable", "1.0.0").await.unwrap();
            assert_eq!(release.version, "2.0.0");
            assert_eq!(release.note.as_deref(), Some("note"));
        }
    }

    #[tokio::test]
    async fn missing_version_name_is_an_invalid_response() {
        let client = StubClient::new().with_body(
            "latest",
            200,
            envelope_json(0, "success", r#"{"release_note": "note"}"#),
        );
        let error = check(&client, "m9a", "stable", "1.0.0").await.unwrap_err();
        assert_eq!(error.failure, UpdateFailure::InvalidResponse);
    }

    #[tokio::test]
    async fn precheck_is_anonymous_and_fails_quietly() {
        let client = StubClient::new().with_body(
            "latest",
            200,
            envelope_json(0, "success", r#"{"version_name": "1.2.3"}"#),
        );
        let release = precheck(&client, "m9a", "stable", "1.0.0")
            .await
            .expect("a successful check pins the version");
        assert_eq!(release.version, "1.2.3");
        assert!(!client.requested_urls()[0].contains("cdk="));

        let missing = StubClient::new().with_body(
            "latest",
            404,
            envelope_json(8001, "resource not found", "null"),
        );
        assert!(precheck(&missing, "m9a", "stable", "1.0.0").await.is_none());

        let failed = StubClient::new();
        assert!(precheck(&failed, "m9a", "stable", "1.0.0").await.is_none());

        let blank = StubClient::new();
        assert!(precheck(&blank, "   ", "stable", "1.0.0").await.is_none());
        assert!(blank.requested_urls().is_empty());
    }

    #[test]
    fn rid_normalization_trims_and_rejects_blank() {
        assert_eq!(normalize_rid("  m9a  "), Some("m9a".to_string()));
        assert_eq!(normalize_rid("   "), None);
    }
    #[tokio::test]
    async fn verification_needs_no_download_url_or_version_and_uses_official_error_codes() {
        let client = StubClient::new().with_body(
            "latest",
            200,
            envelope_json(0, "ok", r#"{"cdk_expired_time":1800000000}"#),
        );
        assert_eq!(
            validate_credential(&client, "m9a", "stable", "test")
                .await
                .unwrap(),
            Some(1800000000)
        );
        assert!(client.requested_urls()[0].contains("cdk=test"));
        for (code, expected) in [
            (7001, UpdateFailure::CdkExpired),
            (7002, UpdateFailure::CdkInvalid),
            (7003, UpdateFailure::CdkQuotaExceeded),
            (7004, UpdateFailure::CdkMismatch),
            (7005, UpdateFailure::CdkDisabled),
        ] {
            let client =
                StubClient::new().with_body("latest", 403, envelope_json(code, "error", "null"));
            assert_eq!(
                validate_credential(&client, "m9a", "stable", "test")
                    .await
                    .unwrap_err(),
                expected
            );
        }
    }
}
