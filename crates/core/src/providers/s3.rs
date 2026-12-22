//! Amazon S3 and compatible storage. Folders are key prefixes: the id of a folder is
//! `bucket/prefix/`, of a file `bucket/key`, and the empty id lists the buckets.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use aws_sdk_s3::{
    Client,
    config::{
        BehaviorVersion, Credentials, Region, RequestChecksumCalculation,
        ResponseChecksumValidation,
    },
    error::{DisplayErrorContext, ProvideErrorMetadata, SdkError},
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart, Grant},
};
use aws_smithy_runtime_api::client::{
    http::{HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn},
    orchestrator::HttpRequest,
    result::ConnectorError,
};
use aws_smithy_types::body::SdkBody;

use crate::provider::{
    Connect, Details, Entry, Field, FieldKind, Kind, Provider, ProviderInfo, Reader, read_chunk,
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "s3",
    label: "S3",
    icon: "cloud",
    note: "Amazon S3 and compatible storage: MinIO, Cloudflare R2, Backblaze B2, Wasabi…",
    fields: &[
        Field::text("access_key", "Access key ID").hint("Leave empty for public buckets."),
        Field::secret("secret_key", "Secret access key"),
        Field::text("region", "Region").default("us-east-1"),
        Field::text("endpoint", "Endpoint")
            .placeholder("https://minio.example.com")
            .hint("Leave empty for Amazon S3."),
        Field::text("bucket", "Bucket")
            .hint("Optional. Needed when the key may not list the buckets."),
        Field::of("path_style", "Path-style addresses", FieldKind::Switch)
            .hint("https://host/bucket instead of https://bucket.host. MinIO needs it."),
        Field::secret("session_token", "Session token").hint("Only for temporary credentials."),
    ],
    connect: |c| Box::pin(connect(c)),
};

/// S3 copies up to 5 GiB in one request.
const COPY_LIMIT: u64 = 5 * 1024 * 1024 * 1024;
const PART: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;

struct S3 {
    client: Client,
    bucket: String,
}

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let v = &c.values;
    let http = Connector(c.net.http()?);
    let mut config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(match v.get("region") {
            "" => "us-east-1".to_string(),
            r => r.to_string(),
        }))
        .force_path_style(v.is_on("path_style"))
        .http_client(http_client_fn(move |_, _| {
            SharedHttpConnector::new(http.clone())
        }));
    config = if v.get("access_key").is_empty() {
        config.allow_no_auth()
    } else {
        let token = v.get("session_token");
        config.credentials_provider(Credentials::new(
            v.get("access_key"),
            v.get("secret_key"),
            (!token.is_empty()).then(|| token.to_string()),
            None,
            "drive",
        ))
    };
    if !v.get("endpoint").is_empty() {
        let mut endpoint = v.get("endpoint").to_string();
        if !endpoint.contains("://") {
            endpoint = format!("https://{endpoint}");
        }
        config = config
            .endpoint_url(endpoint)
            // Many compatible servers reject the newer default checksums.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
    }
    let s3 = S3 {
        client: Client::from_conf(config.build()),
        bucket: v.get("bucket").trim_matches('/').into(),
    };
    s3.list(&s3.root()).await?;
    Ok(Arc::new(s3))
}

/// Sends the SDK's requests through our HTTP client, and so through the tunnel.
#[derive(Clone, Debug)]
struct Connector(crate::net::Http);

impl HttpConnector for Connector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let client = self.0.clone();
        HttpConnectorFuture::new(async move {
            let request = request
                .try_into_http1x()
                .map_err(|e| ConnectorError::user(e.into()))?
                .map(reqwest::Body::wrap);
            let request = request
                .try_into()
                .map_err(|e: reqwest::Error| ConnectorError::user(e.into()))?;
            let response = client.execute(request).await.map_err(|e| {
                if e.is_timeout() {
                    ConnectorError::timeout(e.into())
                } else {
                    ConnectorError::io(e.into())
                }
            })?;
            http::Response::<reqwest::Body>::from(response)
                .map(SdkBody::from_body_1_x)
                .try_into()
                .map_err(|e: aws_smithy_runtime_api::http::HttpError| {
                    ConnectorError::other(e.into(), None)
                })
        })
    }
}

/// The server's own message instead of the SDK's debug output.
fn explain<E, R>(err: SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    if let SdkError::ServiceError(e) = &err {
        let e = e.err();
        match (e.code(), e.message()) {
            (Some("PermanentRedirect"), _) => {
                return anyhow!("The bucket is in another region: change it in the connection");
            }
            (Some(code), Some(message)) => return anyhow!("{message} ({code})"),
            (Some(code), None) => return anyhow!("{code}"),
            _ => {}
        }
    }
    anyhow!("{}", DisplayErrorContext(&err))
}

fn split(id: &str) -> Result<(&str, &str)> {
    match id.split_once('/') {
        Some((bucket, key)) if !bucket.is_empty() => Ok((bucket, key)),
        _ => bail!("Choose a bucket first"),
    }
}

/// `x-amz-copy-source`, whose key is URL-encoded except for the slashes.
fn copy_source(bucket: &str, key: &str) -> String {
    let key = key.split('/').map(|part| {
        // form encoding differs from a path only in the space.
        url::form_urlencoded::byte_serialize(part.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
    });
    format!("{bucket}/{}", key.collect::<Vec<_>>().join("/"))
}

impl S3 {
    fn root(&self) -> String {
        if self.bucket.is_empty() {
            String::new()
        } else {
            format!("{}/", self.bucket)
        }
    }

    /// Every key under a prefix, with its size.
    async fn keys(&self, bucket: &str, prefix: &str) -> Result<Vec<(String, u64)>> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .into_paginator()
            .send();
        let mut out = Vec::new();
        while let Some(page) = pages.next().await {
            for o in page.map_err(explain)?.contents.unwrap_or_default() {
                out.push((o.key.unwrap_or_default(), o.size.unwrap_or(0) as u64));
            }
        }
        Ok(out)
    }

    async fn copy_key(
        &self,
        bucket: &str,
        key: &str,
        size: u64,
        to_bucket: &str,
        to: &str,
    ) -> Result<()> {
        let source = copy_source(bucket, key);
        if size <= COPY_LIMIT {
            let request = self
                .client
                .copy_object()
                .copy_source(source)
                .bucket(to_bucket)
                .key(to);
            return request.send().await.map(drop).map_err(explain);
        }
        let part = PART.max(size.div_ceil(MAX_PARTS)) * 16;
        self.multipart(to_bucket, to, async |upload, parts| {
            for (i, start) in (0..size).step_by(part as usize).enumerate() {
                let number = i as i32 + 1;
                let end = (start + part).min(size) - 1;
                let copied = self
                    .client
                    .upload_part_copy()
                    .copy_source(&source)
                    .copy_source_range(format!("bytes={start}-{end}"))
                    .bucket(to_bucket)
                    .key(to)
                    .upload_id(upload)
                    .part_number(number)
                    .send()
                    .await
                    .map_err(explain)?;
                let tag = copied.copy_part_result.and_then(|r| r.e_tag);
                parts.push(
                    CompletedPart::builder()
                        .part_number(number)
                        .set_e_tag(tag)
                        .build(),
                );
            }
            Ok(())
        })
        .await
    }

    /// Runs a multipart upload, and discards its parts when something fails.
    async fn multipart(
        &self,
        bucket: &str,
        key: &str,
        send: impl AsyncFnOnce(&str, &mut Vec<CompletedPart>) -> Result<()>,
    ) -> Result<()> {
        let created = self
            .client
            .create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(explain)?;
        let upload = created.upload_id.context("The server started no upload")?;
        let mut parts = Vec::new();
        let result = async {
            send(&upload, &mut parts).await?;
            let parts = CompletedMultipartUpload::builder()
                .set_parts(Some(parts))
                .build();
            self.client
                .complete_multipart_upload()
                .bucket(bucket)
                .key(key)
                .upload_id(&upload)
                .multipart_upload(parts)
                .send()
                .await
                .map(drop)
                .map_err(explain)
        }
        .await;
        if result.is_err() {
            let abort = self.client.abort_multipart_upload();
            let _ = abort
                .bucket(bucket)
                .key(key)
                .upload_id(&upload)
                .send()
                .await;
        }
        result
    }

    async fn delete_key(&self, bucket: &str, key: &str) -> Result<()> {
        // One by one: not every compatible server supports deleting in bulk.
        self.client
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map(drop)
            .map_err(explain)
    }

    async fn delete_keys(&self, bucket: &str, keys: &[(String, u64)]) -> Result<()> {
        use futures::{StreamExt, TryStreamExt};
        let all: Vec<_> = keys
            .iter()
            .map(|(key, _)| self.delete_key(bucket, key))
            .collect();
        futures::stream::iter(all)
            .buffer_unordered(16)
            .try_collect()
            .await
    }
}

fn grants(list: Option<Vec<Grant>>) -> Vec<(String, String)> {
    list.unwrap_or_default()
        .into_iter()
        .map(|g| {
            let who = g
                .grantee
                .and_then(|w| w.display_name.or(w.email_address).or(w.uri).or(w.id));
            // Group grantees are URLs such as …/groups/global/AllUsers.
            let who = who.map(|w| w.rsplit('/').next().unwrap_or(&w).to_string());
            let what = g.permission.map(|p| p.as_str().to_string());
            (
                who.unwrap_or_else(|| "Unknown".into()),
                what.unwrap_or_default(),
            )
        })
        .collect()
}

#[async_trait]
impl Provider for S3 {
    async fn start(&self) -> Result<Vec<Entry>> {
        if self.bucket.is_empty() {
            return Ok(vec![Entry::new("", "Buckets", Kind::Folder)]);
        }
        Ok(vec![Entry::new(self.root(), &self.bucket, Kind::Folder)])
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if dir.is_empty() {
            let mut pages = self.client.list_buckets().into_paginator().send();
            let mut out = Vec::new();
            while let Some(page) = pages.next().await {
                for b in page.map_err(explain)?.buckets.unwrap_or_default() {
                    let name = b.name.unwrap_or_default();
                    let mut e = Entry::new(format!("{name}/"), name, Kind::Folder);
                    e.modified = b.creation_date.map(|d| d.secs());
                    out.push(e);
                }
            }
            return Ok(out);
        }
        let (bucket, prefix) = split(dir)?;
        let request = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .delimiter("/");
        let mut pages = request.into_paginator().send();
        let mut out = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(explain)?;
            for p in page.common_prefixes.unwrap_or_default() {
                let key = p.prefix.unwrap_or_default();
                let name = key[prefix.len()..].trim_end_matches('/').to_string();
                out.push(Entry::new(format!("{bucket}/{key}"), name, Kind::Folder));
            }
            for o in page.contents.unwrap_or_default() {
                let key = o.key.unwrap_or_default();
                // The marker object of the folder itself.
                if key == prefix {
                    continue;
                }
                let name = key[prefix.len()..].to_string();
                let mut e = Entry::new(format!("{bucket}/{key}"), name, Kind::File);
                e.size = o.size.map(|s| s as u64);
                e.modified = o.last_modified.map(|d| d.secs());
                out.push(e);
            }
        }
        Ok(out)
    }

    async fn details(&self, e: &Entry) -> Result<Details> {
        let (bucket, key) = split(&e.id)?;
        let mut d = Details::default();
        if key.is_empty() {
            if let Ok(acl) = self.client.get_bucket_acl().bucket(bucket).send().await {
                d.owner = acl.owner.and_then(|o| o.display_name.or(o.id));
                d.grants = grants(acl.grants);
            }
            return Ok(d);
        }
        if e.is_dir() {
            // A prefix has no properties of its own.
            return Ok(d);
        }
        let head = self
            .client
            .head_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(explain)?;
        let class = head.storage_class.map(|c| c.as_str().to_string());
        for (label, value) in [
            ("Content type", head.content_type),
            ("Storage class", class),
            ("ETag", head.e_tag),
            ("Version", head.version_id),
        ] {
            if let Some(value) = value {
                d.extra.push((label.into(), value));
            }
        }
        // Reading the ACL is a separate right, and some servers have none.
        if let Ok(acl) = self
            .client
            .get_object_acl()
            .bucket(bucket)
            .key(key)
            .send()
            .await
        {
            d.owner = acl.owner.and_then(|o| o.display_name.or(o.id));
            d.grants = grants(acl.grants);
        }
        Ok(d)
    }

    async fn read(&self, file: &Entry) -> Result<Reader> {
        let (bucket, key) = split(&file.id)?;
        let got = self
            .client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(explain)?;
        Ok(Box::pin(got.body.into_async_read()))
    }

    async fn write(
        &self,
        dir: &str,
        name: &str,
        size: Option<u64>,
        _replace: Option<&Entry>,
        mut data: Reader,
    ) -> Result<()> {
        let (bucket, prefix) = split(dir)?;
        let key = &format!("{prefix}{name}");
        // Large enough parts for the size, and for 156 GiB when it is not known.
        let part = PART.max(size.unwrap_or(0).div_ceil(MAX_PARTS)) as usize;
        let first = read_chunk(&mut data, part).await?;
        if first.len() < part {
            let put = self.client.put_object().bucket(bucket).key(key);
            return put
                .body(ByteStream::from(first))
                .send()
                .await
                .map(drop)
                .map_err(explain);
        }
        self.multipart(bucket, key, async move |upload, parts| {
            let mut chunk = first;
            // shortcut: parts go one at a time; send several at once if uploads feel slow.
            while !chunk.is_empty() {
                let number = parts.len() as i32 + 1;
                let sent = self
                    .client
                    .upload_part()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(upload)
                    .part_number(number)
                    .body(ByteStream::from(chunk))
                    .send()
                    .await
                    .map_err(explain)?;
                parts.push(
                    CompletedPart::builder()
                        .part_number(number)
                        .set_e_tag(sent.e_tag)
                        .build(),
                );
                chunk = read_chunk(&mut data, part).await?;
            }
            Ok(())
        })
        .await
    }

    async fn mkdir(&self, dir: &str, name: &str) -> Result<Entry> {
        if dir.is_empty() {
            bail!("Drive does not create buckets: use the provider's console")
        }
        let (bucket, prefix) = split(dir)?;
        let key = format!("{prefix}{name}/");
        let put = self.client.put_object().bucket(bucket).key(&key);
        put.body(ByteStream::default())
            .send()
            .await
            .map_err(explain)?;
        Ok(Entry::new(format!("{bucket}/{key}"), name, Kind::Folder))
    }

    async fn remove(&self, e: &Entry) -> Result<()> {
        let (bucket, key) = split(&e.id)?;
        if key.is_empty() {
            bail!("Drive does not delete buckets: use the provider's console")
        }
        if e.is_dir() {
            let keys = self.keys(bucket, key).await?;
            return self.delete_keys(bucket, &keys).await;
        }
        self.delete_key(bucket, key).await
    }

    async fn rename(&self, e: &Entry, name: &str) -> Result<()> {
        let (bucket, key) = split(&e.id)?;
        if key.is_empty() {
            bail!("A bucket cannot be renamed")
        }
        let base = key.trim_end_matches('/');
        let dir = &base[..base.rfind('/').map_or(0, |i| i + 1)];
        if !e.is_dir() {
            self.copy_key(
                bucket,
                key,
                e.size.unwrap_or(0),
                bucket,
                &format!("{dir}{name}"),
            )
            .await?;
            return self.delete_key(bucket, key).await;
        }
        // S3 has no rename: everything is copied before anything is deleted.
        let keys = self.keys(bucket, key).await?;
        for (from, size) in &keys {
            let to = format!("{dir}{name}/{}", &from[key.len()..]);
            self.copy_key(bucket, from, *size, bucket, &to).await?;
        }
        self.delete_keys(bucket, &keys).await
    }

    async fn copy(&self, e: &Entry, dir: &str, name: &str, _: Option<&Entry>) -> Result<bool> {
        if e.is_dir() {
            return Ok(false);
        }
        let ((bucket, key), (to, prefix)) = (split(&e.id)?, split(dir)?);
        self.copy_key(
            bucket,
            key,
            e.size.unwrap_or(0),
            to,
            &format!("{prefix}{name}"),
        )
        .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_copy_sources() {
        assert_eq!(
            copy_source("b", "a b/it's+é.txt"),
            "b/a%20b/it%27s%2B%C3%A9.txt"
        );
    }
}
