use anyhow::Context;
use async_trait::async_trait;
use aws_sdk_s3::operation::put_object::PutObjectOutput;
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use mockall::automock;
use tracing::info;


#[async_trait]
#[automock]
pub trait FileHost: Send + Sync {
    async fn upload(&self, bytes: Bytes, key: &str) -> anyhow::Result<UploadResult>;
    async fn rename(&self, old_key: &str, new_key: &str) -> anyhow::Result<()>;
    /// Reads back a file uploaded at `key`.
    /// @since 261106
    async fn download(&self, key: &str) -> anyhow::Result<Bytes>;
    /// Extracts the storage key from a `public_url` hosted by this file host.
    /// Returns `None` if the URL does not match this file host's domain/scheme.
    /// @since 261215
    fn key_from_public_url(&self, url: &str) -> Option<String>;
    /// Returns whether an object exists at `key`.
    /// @since 261216
    async fn exists(&self, key: &str) -> anyhow::Result<bool>;
    /// Copies an object within the same bucket while replacing its metadata
    /// (`MetadataDirective::Replace`), e.g. to publish VRChat fixed-slot R2 covers.
    /// @since 261217
    async fn copy_with_metadata(
        &self,
        source_key: &str,
        dest_key: &str,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()>;
    /// Deletes the object at `key`. Succeeds if there is none.
    /// @since 261227
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
}

pub struct S3FileHost {
    bucket_name: String,
    client: aws_sdk_s3::Client,
    public_domain: String,
}


impl S3FileHost {
    pub fn new(bucket_name: String, client: aws_sdk_s3::Client, public_domain: String) -> Self {
        S3FileHost {
            bucket_name,
            client,
            public_domain,
        }
    }
}

#[async_trait]
impl FileHost for S3FileHost {
    async fn upload(&self, bytes: Bytes, key: &str) -> anyhow::Result<UploadResult> {
        info!("Uploading file {} to r2. Total: {} bytes", key, bytes.len());
        let body = ByteStream::from(bytes);
        let result = self
            .client
            .put_object()
            .bucket(self.bucket_name.clone())
            .body(body)
            .key(key)
            .set_content_type(content_type_for_key(key).map(str::to_string))
            .send()
            .await
            .with_context(|| format!("Failed to upload {}", key))?;
        let url = format!("https://{}/{}", self.public_domain, key);
        info!("Uploaded to {}", url);
        Ok(UploadResult {
            output: result,
            public_url: url,
        })
    }

    async fn rename(&self, old_key: &str, new_key: &str) -> anyhow::Result<()> {
        self.client
            .copy_object()
            .bucket(self.bucket_name.clone())
            .copy_source(format!("/{}/{}", self.bucket_name, old_key))
            .key(new_key)
            .send()
            .await
            .with_context(|| format!("Failed to rename {}", old_key))?;
        Ok(())
    }

    async fn download(&self, key: &str) -> anyhow::Result<Bytes> {
        let output = self
            .client
            .get_object()
            .bucket(self.bucket_name.clone())
            .key(key)
            .send()
            .await
            .with_context(|| format!("Failed to download {}", key))?;
        let bytes = output.body.collect().await
            .with_context(|| format!("Failed to read {}", key))?
            .into_bytes();
        Ok(bytes)
    }

    fn key_from_public_url(&self, url: &str) -> Option<String> {
        let base_raw = if self.public_domain.contains("://") {
            format!("{}/", self.public_domain.trim_end_matches('/'))
        } else {
            format!("https://{}/", self.public_domain.trim_end_matches('/'))
        };
        let base = url::Url::parse(&base_raw).ok()?;
        let parsed = url::Url::parse(url).ok()?;
        if parsed.scheme() != "https"
            || base.scheme() != "https"
            || parsed.host_str() != base.host_str()
            || parsed.port_or_known_default() != base.port_or_known_default()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return None;
        }
        let key = parsed.path().strip_prefix(base.path())?;
        if key.is_empty() || key.starts_with('/') {
            return None;
        }
        Some(key.to_string())
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        match self
            .client
            .head_object()
            .bucket(self.bucket_name.clone())
            .key(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(aws_sdk_s3::error::SdkError::ServiceError(ref err))
                if err.err().is_not_found() || err.raw().status().as_u16() == 404 =>
            {
                Ok(false)
            }
            Err(e) => Err(e).with_context(|| format!("Failed to head {}", key)),
        }
    }

    async fn copy_with_metadata(
        &self,
        source_key: &str,
        dest_key: &str,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()> {
        self.client
            .copy_object()
            .bucket(self.bucket_name.clone())
            .copy_source(encode_copy_source(&self.bucket_name, source_key))
            .key(dest_key)
            .metadata_directive(aws_sdk_s3::types::MetadataDirective::Replace)
            .content_type(content_type)
            .cache_control(cache_control)
            .send()
            .await
            .with_context(|| format!("Failed to copy {} to {}", source_key, dest_key))?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.client
            .delete_object()
            .bucket(self.bucket_name.clone())
            .key(key)
            .send()
            .await
            .with_context(|| format!("Failed to delete {}", key))?;
        Ok(())
    }
}

/// Percent-encodes an S3 `CopySource` (`/{bucket}/{key}`) per S3 spec while preserving `/`
/// path separators so keys containing spaces, `%`, `#`, or non-ASCII characters copy reliably.
pub fn encode_copy_source(bucket: &str, source_key: &str) -> String {
    let encoded_key = source_key
        .split('/')
        .map(|seg| urlencoding::encode(seg))
        .collect::<Vec<_>>()
        .join("/");
    format!("/{}/{}", urlencoding::encode(bucket), encoded_key)
}

/// Content-Type to store with an object, guessed from its key's extension. Without one, R2 serves
/// the object as `application/octet-stream`, and search engines may not treat cover images as
/// images. Returns `None` for extensions we don't recognize, so the object is stored as before.
pub fn content_type_for_key(key: &str) -> Option<&'static str> {
    let ext = key.rsplit_once('.')?.1.to_ascii_lowercase();
    let content_type = match ext.as_str() {
        "webp" => "image/webp",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "avif" => "image/avif",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "xml" => "application/xml",
        _ => return None,
    };
    Some(content_type)
}

pub struct UploadResult {
    pub output: PutObjectOutput,
    pub public_url: String,
}

#[cfg(test)]
mod tests {
    use super::{content_type_for_key, encode_copy_source, FileHost, S3FileHost};

    #[test]
    fn encode_copy_source_preserves_slashes_and_encodes_special_chars() {
        assert_eq!(
            encode_copy_source("my-bucket", "images/cover/abc.webp.jpg"),
            "/my-bucket/images/cover/abc.webp.jpg"
        );
        assert_eq!(
            encode_copy_source("my-bucket", "images/cover/my file#1%20.jpg"),
            "/my-bucket/images/cover/my%20file%231%2520.jpg"
        );
    }

    #[test]
    fn content_type_from_extension() {
        assert_eq!(content_type_for_key("images/cover/abc.webp"), Some("image/webp"));
        assert_eq!(content_type_for_key("images/cover/abc.webp.jpg"), Some("image/jpeg"));
        assert_eq!(content_type_for_key("images/cover/abc.JPG"), Some("image/jpeg"));
        assert_eq!(content_type_for_key("songs/abc.flac"), Some("audio/flac"));
        assert_eq!(content_type_for_key("sitemap/secret/index.xml"), Some("application/xml"));
        assert_eq!(content_type_for_key("songs/abc.aac"), None);
        assert_eq!(content_type_for_key("no-extension"), None);
    }

    #[tokio::test]
    async fn key_from_public_url_accepts_only_matching_https_host() {
        let cfg = aws_sdk_s3::Config::builder()
            .region(aws_sdk_s3::config::Region::new("auto"))
            .behavior_version_latest()
            .build();
        let host = S3FileHost::new(
            "bucket".to_string(),
            aws_sdk_s3::Client::from_conf(cfg),
            "storage.example.com".to_string(),
        );
        assert_eq!(
            host.key_from_public_url("https://storage.example.com/images/cover/abc.webp").as_deref(),
            Some("images/cover/abc.webp")
        );
        assert_eq!(
            host.key_from_public_url("https://STORAGE.EXAMPLE.COM/images/cover/abc.webp").as_deref(),
            Some("images/cover/abc.webp")
        );
        assert_eq!(host.key_from_public_url("http://storage.example.com/images/cover/abc.webp"), None);
        assert_eq!(host.key_from_public_url("https://evil.com/images/cover/abc.webp"), None);
        assert_eq!(host.key_from_public_url("https://storage.example.com.evil.com/images/cover/abc.webp"), None);
        assert_eq!(host.key_from_public_url("https://storage.example.com@evil.com/images/cover/abc.webp"), None);
        assert_eq!(host.key_from_public_url("https://storage.example.com/images/cover/abc.webp?x=1"), None);
        assert_eq!(host.key_from_public_url("https://storage.example.com/images/cover/abc.webp#frag"), None);
        assert_eq!(host.key_from_public_url("https://storage.example.com/"), None);
        assert_eq!(host.key_from_public_url("not-a-url"), None);
    }
}
