//! Loads an entry from S3 with several connections at once, as one alone only gets about 100 MB/s, while GitHub's client
//! reads it as a single stream.

use crate::access::Bucket;
use crate::error::Error;
use crate::http::Body;
use crate::s3::{Object, S3};
use futures_util::{StreamExt, TryStreamExt, stream};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::Semaphore;

const PART_SIZE: u64 = 8 * 1024 * 1024;
/// More are somewhat faster on large instances, but also need more memory: two parts per connection at most.
const CONNECTIONS: usize = 12;

pub struct Downloads {
    s3: S3,
    /// Shared by all downloads, as e.g. Gradle restores many entries at the same time.
    connections: Arc<Semaphore>,
}

impl Downloads {
    pub fn new(s3: S3) -> Self {
        Self { s3, connections: Arc::new(Semaphore::new(2 * CONNECTIONS)) }
    }

    pub fn stream(&self, bucket: Arc<Bucket>, object: Arc<Object>, range: Range<u64>) -> Body {
        let (s3, connections) = (self.s3.clone(), self.connections.clone());
        let parts = stream::iter(parts(range))
            .map(move |part| {
                let (s3, bucket, object, connections) =
                    (s3.clone(), bucket.clone(), object.clone(), connections.clone());
                // As a task, so that parts keep loading while the client is busy with an earlier one
                let task = tokio::spawn(async move {
                    let _permit = connections.acquire().await.expect("the semaphore is never closed");
                    s3.get(&bucket, &object, part.start, part.end - part.start).await
                });
                async move { task.await.map_err(|e| Error::new(e.to_string()))? }
            })
            .buffered(CONNECTIONS)
            .map_ok(|content| stream::iter(content).map(|piece| Ok(Frame::data(piece))))
            .try_flatten()
            .inspect_err(|e| crate::log!("Download failed: {e}"));
        StreamBody::new(parts).boxed_unsync()
    }
}

fn parts(range: Range<u64>) -> impl Iterator<Item = Range<u64>> {
    let end = range.end;
    (range.start..end)
        .step_by(usize::try_from(PART_SIZE).unwrap_or(usize::MAX))
        .map(move |start| start..end.min(start + PART_SIZE))
}

/// The range asked for, e.g. `bytes=0-99`. `None` if it isn't valid for a file of this size.
pub fn parse_range(header: &str, size: u64) -> Option<Range<u64>> {
    let (start, end) = header.strip_prefix("bytes=")?.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() { size } else { end.parse::<u64>().ok()?.checked_add(1)?.min(size) };
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(0..10));
        assert_eq!(parse_range("bytes=90-", 100), Some(90..100));
        assert_eq!(parse_range("bytes=90-200", 100), Some(90..100));
        for invalid in ["", "bytes=", "bytes=-5", "bytes=100-", "bytes=5-4", "bytes=0-1,3-4", "items=0-1"] {
            assert_eq!(parse_range(invalid, 100), None, "{invalid}");
        }
    }

    #[test]
    fn split_into_parts() {
        assert_eq!(parts(0..0).count(), 0);
        assert_eq!(
            parts(5..PART_SIZE * 2 + 6).collect::<Vec<_>>(),
            [5..PART_SIZE + 5, PART_SIZE + 5..PART_SIZE * 2 + 5, PART_SIZE * 2 + 5..PART_SIZE * 2 + 6]
        );
    }
}
