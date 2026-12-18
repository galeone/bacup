// Copyright 2022-2026 Paolo Galeone <nessuno@nerdz.eu>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use aws_credential_types::provider::SharedCredentialsProvider;
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::{ByteStream, Length};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client;
use aws_types::region::Region;

use crate::config::AwsConfig;
use crate::remotes::remote;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use log::{info, warn};
use std::io;

#[derive(Clone)]
pub struct AwsBucket {
    name: String,
    bucket: Bucket,
}

#[derive(Clone)]
struct Bucket {
    client: Client,
    bucket_name: String,
}

#[derive(Debug)]
pub enum AwsError {
    RemoteError(Box<aws_sdk_s3::Error>),
    /// The request never got an answer from S3: DNS, connect or I/O
    /// failure, timeout, or a 5xx. Retrying later may succeed.
    Unreachable(Box<aws_sdk_s3::Error>),
    LocalError(io::Error),
    GenericError(String),
}

impl AwsError {
    /// Whether the error is a network failure that may go away on its own
    /// (e.g. DNS not ready yet at boot), as opposed to a configuration error.
    pub fn is_transient(&self) -> bool {
        matches!(self, AwsError::Unreachable(_))
    }

    /// Converts a failed request, keeping apart the errors where S3 was not
    /// reached from the ones S3 answered (bad credentials, missing bucket...).
    fn from_request<E>(error: SdkError<E, HttpResponse>) -> AwsError
    where
        aws_sdk_s3::Error: From<SdkError<E, HttpResponse>>,
    {
        let unreachable = match &error {
            SdkError::DispatchFailure(_)
            | SdkError::TimeoutError(_)
            | SdkError::ResponseError(_) => true,
            SdkError::ServiceError(context) => context.raw().status().is_server_error(),
            _ => false,
        };
        let error = Box::new(aws_sdk_s3::Error::from(error));
        if unreachable {
            AwsError::Unreachable(error)
        } else {
            AwsError::RemoteError(error)
        }
    }
}

impl From<io::Error> for AwsError {
    fn from(err: io::Error) -> Self {
        AwsError::LocalError(err)
    }
}

impl From<aws_sdk_s3::Error> for AwsError {
    fn from(err: aws_sdk_s3::Error) -> Self {
        AwsError::RemoteError(Box::new(err))
    }
}

impl Bucket {
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>, AwsError> {
        // list_objects_v2 returns at most 1000 keys per page; follow the
        // continuation token until the prefix is fully enumerated, otherwise
        // keep_last pruning would only see the first 1000 objects.
        let prefix = prefix.trim_start_matches('/');
        let mut continuation_token: Option<String> = None;
        let mut ret: Vec<String> = vec![];
        loop {
            let mut lister = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket_name)
                .prefix(prefix);
            if let Some(token) = &continuation_token {
                lister = lister.continuation_token(token);
            }
            let response = lister.send().await.map_err(AwsError::from_request)?;
            for res in response.contents.iter() {
                for object in res {
                    ret.push(object.key.as_ref().unwrap().to_owned());
                }
            }
            match (
                response.is_truncated().unwrap_or(false),
                response.next_continuation_token,
            ) {
                (true, Some(token)) => continuation_token = Some(token),
                _ => break,
            }
        }
        Ok(ret)
    }

    pub async fn put_object(&self, remote_path: &str, path: &Path) -> Result<(), AwsError> {
        // https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html
        use get_file_size::GetFileSize;
        const CHUNK_SIZE: u64 = 1024 * 1024 * 1024; // 1024 MiB
        const MAX_CHUNKS: u64 = 10000; // 1024 * 10000 ~= 9.7 TiB max

        let file_size = path.file_size().await.unwrap_or_default();

        let remote_path = remote_path.trim_start_matches('/');
        info!(
            "Uploading file {} ({:.2} MB) to {}",
            path.display(),
            file_size as f64 / 1_048_576.0,
            remote_path
        );

        if file_size <= CHUNK_SIZE {
            // Stream the file directly instead of buffering it in memory;
            // ByteStream::from_path sets Content-Length from file metadata.
            let body = ByteStream::from_path(path)
                .await
                .map_err(std::io::Error::other)?;
            let response = self
                .client
                .put_object()
                .bucket(&self.bucket_name)
                .key(remote_path)
                .body(body)
                .send()
                .await;

            if response.is_err() {
                return Err(AwsError::RemoteError(Box::new(
                    response.err().unwrap().into(),
                )));
            }
        } else {
            // Multipart upload

            let multipart_upload_res = self
                .client
                .create_multipart_upload()
                .bucket(&self.bucket_name)
                .key(remote_path)
                .send()
                .await;
            if multipart_upload_res.is_err() {
                return Err(AwsError::RemoteError(Box::new(
                    multipart_upload_res.err().unwrap().into(),
                )));
            }
            let multipart_upload_res = multipart_upload_res.unwrap();
            info!(
                "Multipart upload initiated for {} ({:.2} MB)",
                remote_path,
                file_size as f64 / 1_048_576.0
            );

            let upload_id = multipart_upload_res
                .upload_id()
                .ok_or(AwsError::GenericError(
                    "Missing upload_id after CreateMultipartUpload".to_string(),
                ))?;

            let mut chunk_count = (file_size / CHUNK_SIZE) + 1;
            let mut size_of_last_chunk = file_size % CHUNK_SIZE;
            if size_of_last_chunk == 0 {
                size_of_last_chunk = CHUNK_SIZE;
                chunk_count -= 1;
            }
            info!(
                "Will upload {} chunks ({:.2} MB each)",
                chunk_count,
                CHUNK_SIZE as f64 / 1_048_576.0
            );

            if chunk_count > MAX_CHUNKS {
                self.abort_multipart_upload(remote_path, upload_id).await;
                return Err(AwsError::GenericError(format!(
                    "Too many chunks: {} > {}",
                    chunk_count, MAX_CHUNKS
                )));
            }

            let mut upload_parts: Vec<aws_sdk_s3::types::CompletedPart> = Vec::new();

            for chunk_index in 0..chunk_count {
                let this_chunk = if chunk_count - 1 == chunk_index {
                    size_of_last_chunk
                } else {
                    CHUNK_SIZE
                };
                info!(
                    "Uploading chunk {} of {} ({:.2} MB) to {}",
                    chunk_index + 1,
                    chunk_count,
                    this_chunk as f64 / 1_048_576.0,
                    remote_path
                );

                let this_chunk = if chunk_count - 1 == chunk_index {
                    size_of_last_chunk
                } else {
                    CHUNK_SIZE
                };
                let stream = ByteStream::read_from()
                    .path(path)
                    .offset(chunk_index * CHUNK_SIZE)
                    .length(Length::Exact(this_chunk))
                    .build()
                    .await
                    .unwrap();

                // Chunk index needs to start at 0, but part numbers start at 1.
                let part_number = (chunk_index as i32) + 1;
                let upload_part_res = self
                    .client
                    .upload_part()
                    .key(remote_path)
                    .bucket(&self.bucket_name)
                    .upload_id(upload_id)
                    .body(stream)
                    .part_number(part_number)
                    .send()
                    .await;

                if upload_part_res.is_err() {
                    self.abort_multipart_upload(remote_path, upload_id).await;
                    return Err(AwsError::RemoteError(Box::new(
                        upload_part_res.err().unwrap().into_service_error().into(),
                    )));
                }
                let upload_part_res = upload_part_res.unwrap();

                upload_parts.push(
                    CompletedPart::builder()
                        .e_tag(upload_part_res.e_tag.unwrap_or_default())
                        .part_number(part_number)
                        .build(),
                );
            }
            info!("Uploaded all {} chunks to {}", chunk_count, remote_path);

            let completed_multipart_upload = CompletedMultipartUpload::builder()
                .set_parts(Some(upload_parts))
                .build();

            let complete_multipart_upload_res = self
                .client
                .complete_multipart_upload()
                .bucket(&self.bucket_name)
                .key(remote_path)
                .multipart_upload(completed_multipart_upload)
                .upload_id(upload_id)
                .send()
                .await;
            if complete_multipart_upload_res.is_err() {
                self.abort_multipart_upload(remote_path, upload_id).await;
                return Err(AwsError::RemoteError(Box::new(
                    complete_multipart_upload_res.err().unwrap().into(),
                )));
            }
            info!(
                "Multipart upload completed successfully for {}",
                remote_path
            );
        }
        Ok(())
    }

    /// Best-effort abort of a multipart upload, so failed uploads don't
    /// leave incomplete parts in the bucket.
    async fn abort_multipart_upload(&self, remote_path: &str, upload_id: &str) {
        match self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket_name)
            .key(remote_path)
            .upload_id(upload_id)
            .send()
            .await
        {
            Ok(_) => info!("Aborted multipart upload for {}", remote_path),
            Err(err) => warn!(
                "Failed to abort multipart upload for {}: {}",
                remote_path, err
            ),
        }
    }

    pub async fn delete(&self, remote_path: &str) -> Result<(), AwsError> {
        info!(
            "Deleting object {} from bucket {}",
            remote_path, self.bucket_name
        );
        let response = self
            .client
            .delete_object()
            .bucket(&self.bucket_name)
            .key(remote_path)
            .send()
            .await;

        if response.is_err() {
            return Err(AwsError::RemoteError(Box::new(
                response.err().unwrap().into(),
            )));
        }
        info!(
            "Successfully deleted {} from bucket {}",
            remote_path, self.bucket_name
        );

        Ok(())
    }
}

impl AwsBucket {
    pub async fn new(config: AwsConfig, bucket_name: &str) -> Result<AwsBucket, AwsError> {
        Self::new_with_retry(config, bucket_name, &[]).await
    }

    /// Like `new`, but when the bucket can't be reached (see
    /// `AwsError::is_transient`) the check is retried after each of `delays`.
    /// Errors S3 answers with, like invalid credentials, fail at once.
    pub async fn new_with_retry(
        config: AwsConfig,
        bucket_name: &str,
        delays: &[Duration],
    ) -> Result<AwsBucket, AwsError> {
        let region = Region::new(config.region);
        let mut builder =
            aws_config::defaults(aws_config::BehaviorVersion::latest()).region(region);
        if let Some(endpoint) = &config.endpoint {
            builder = builder.endpoint_url(endpoint);
        }
        let sdk_config = builder
            .credentials_provider(SharedCredentialsProvider::new(
                aws_credential_types::Credentials::from_keys(
                    config.access_key,
                    config.secret_key,
                    None,
                ),
            ))
            .load()
            .await;

        let mut conf_builder = aws_sdk_s3::config::Builder::from(&sdk_config);
        conf_builder.set_force_path_style(config.force_path_style);
        let client = Client::from_conf(conf_builder.build());
        let bucket = Bucket {
            client,
            bucket_name: bucket_name.to_owned(),
        };

        // Perform a listing request to check if the configuration is ok
        let mut delays = delays.iter();
        loop {
            match bucket.list("").await {
                Ok(_) => break,
                Err(error) if error.is_transient() => match delays.next() {
                    Some(delay) => {
                        warn!(
                            "Bucket {} unreachable, retrying in {:?}: {:?}",
                            bucket_name, delay, error
                        );
                        tokio::time::sleep(*delay).await;
                    }
                    None => return Err(error),
                },
                Err(error) => return Err(error),
            }
        }
        Ok(AwsBucket {
            name: String::from(bucket_name),
            bucket,
        })
    }
}

#[async_trait]
impl remote::Remote for AwsBucket {
    fn name(&self) -> String {
        self.name.clone()
    }

    async fn enumerate(&self, remote_path: &Path) -> Result<Vec<String>, remote::Error> {
        let ret = self.bucket.list(remote_path.to_str().unwrap()).await?;
        Ok(ret)
    }

    async fn delete(&self, remote_path: &Path) -> Result<(), remote::Error> {
        self.bucket.delete(remote_path.to_str().unwrap()).await?;
        Ok(())
    }

    async fn upload_file(&self, path: &Path, remote_path: &Path) -> Result<(), remote::Error> {
        self.bucket
            .put_object(remote_path.to_str().unwrap(), path)
            .await?;
        Ok(())
    }

    async fn upload_file_compressed(
        &self,
        path: &Path,
        remote_path: &Path,
    ) -> Result<(), remote::Error> {
        let compressed_file = self.compress_file(path).await?;
        let remote_path = self.remote_compressed_file_path(remote_path);
        self.bucket
            .put_object(remote_path.to_str().unwrap(), compressed_file.path())
            .await?;
        Ok(())
    }

    async fn upload_folder(
        &self,
        paths: &[PathBuf],
        remote_path: &Path,
    ) -> Result<(), remote::Error> {
        let tot = paths.len();

        let Some(mut local_prefix) = paths.iter().min_by(|a, b| a.cmp(b)) else {
            return Err(remote::Error::LocalError(io::Error::other(
                "no paths to upload",
            )));
        };
        // The local_prefix found is the shortest path inside the folder we want to backup.

        // If it is a folder, we of course don't want to consider this a prefix, but its parent.
        let single_location = paths.len() <= 1;
        let parent: PathBuf;
        if !single_location {
            parent = local_prefix.parent().unwrap().to_path_buf();
            local_prefix = &parent;
        }

        // Strip local prefix from remote paths
        let mut remote_paths: Vec<PathBuf> = Vec::with_capacity(tot);
        for path in paths.iter() {
            match path.strip_prefix(local_prefix) {
                Ok(stripped) => remote_paths.push(remote_path.join(stripped)),
                Err(error) => {
                    return Err(remote::Error::LocalError(io::Error::other(format!(
                        "path {} is not under prefix {}: {}",
                        path.display(),
                        local_prefix.display(),
                        error
                    ))))
                }
            }
        }

        // Upload all the files one by one
        let mut futures = vec![];
        // Add only files - paths are automatically created remotely from the full file path
        for i in 0..tot {
            if paths[i].is_file() {
                futures.push(self.upload_file(&paths[i], &remote_paths[i]));
            }
        }

        futures::future::join_all(futures).await;
        info!(
            "Successfully uploaded {} file(s) to {}",
            tot,
            remote_path.display()
        );
        Ok(())
    }

    async fn upload_folder_compressed(
        &self,
        path: &Path,
        remote_path: &Path,
    ) -> Result<(), remote::Error> {
        if !path.is_dir() {
            return Err(remote::Error::NotADirectory);
        }

        let remote_path = self.remote_archive_path(remote_path);
        let compressed_folder = self.compress_folder(path).await?;
        info!(
            "Uploading compressed folder archive {} to {}",
            compressed_folder.path().display(),
            remote_path.display()
        );
        self.upload_file(compressed_folder.path(), &remote_path)
            .await?;
        info!(
            "Successfully uploaded compressed folder {} to {}",
            path.display(),
            remote_path.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn config(endpoint: String) -> AwsConfig {
        AwsConfig {
            region: "us-east-1".to_string(),
            endpoint: Some(endpoint),
            access_key: "key".to_string(),
            secret_key: "secret".to_string(),
            force_path_style: Some(true),
        }
    }

    const DELAYS: [Duration; 3] = [Duration::from_millis(10); 3];

    /// A fake S3 that answers the i-th request (from 0) with `reply(i)`.
    /// Returns its endpoint and the number of requests served.
    async fn fake_s3(reply: fn(usize) -> (u16, &'static str)) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(AtomicUsize::new(0));
        let counter = served.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let (status, body) = reply(counter.fetch_add(1, Ordering::SeqCst));
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (endpoint, served)
    }

    const LISTING: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>backups</Name><IsTruncated>false</IsTruncated></ListBucketResult>";
    const DENIED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidAccessKeyId</Code><Message>denied</Message></Error>";
    const UNAVAILABLE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>ServiceUnavailable</Code><Message>busy</Message></Error>";

    #[tokio::test]
    async fn a_closed_port_is_transient() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let error = AwsBucket::new(config(endpoint), "backups")
            .await
            .err()
            .unwrap();
        assert!(error.is_transient(), "{:?}", error);
    }

    #[tokio::test]
    async fn invalid_credentials_are_not_retried() {
        let (endpoint, served) = fake_s3(|_| (403, DENIED)).await;
        let error = AwsBucket::new_with_retry(config(endpoint), "backups", &DELAYS)
            .await
            .err()
            .unwrap();
        assert!(!error.is_transient(), "{:?}", error);
        assert!(format!("{:?}", error).contains("InvalidAccessKeyId"));
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retries_until_the_bucket_answers() {
        // The SDK makes 3 attempts per request on its own: the first check
        // fails on 503s 0-2, the retried one gets a 503 and then the listing.
        let (endpoint, served) = fake_s3(|i| {
            if i < 4 {
                (503, UNAVAILABLE)
            } else {
                (200, LISTING)
            }
        })
        .await;
        AwsBucket::new_with_retry(config(endpoint), "backups", &DELAYS)
            .await
            .unwrap();
        assert_eq!(served.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn gives_up_when_the_retries_run_out() {
        let (endpoint, _) = fake_s3(|_| (503, UNAVAILABLE)).await;
        let error = AwsBucket::new_with_retry(config(endpoint), "backups", &DELAYS[..1])
            .await
            .err()
            .unwrap();
        assert!(error.is_transient(), "{:?}", error);
    }
}
