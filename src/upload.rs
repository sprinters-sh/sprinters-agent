//! Turns the uploads of GitHub's and Docker's clients, made for Azure, into uploads to S3.
//!
//! The clients send a file as one request, or as blocks: several at once, each with an id. A list of all ids in order
//! follows at the end. S3 instead wants numbered parts of at least 5 MiB, except for the last one:
//!
//! - GitHub's client sends blocks of 64 MiB. Each becomes several parts, which are uploaded while it still arrives.
//! - Docker's sends blocks of 1 MiB. They are kept in memory until enough consecutive ones for a part have arrived.

use crate::access::Bucket;
use crate::error::{Context, Error, Result};
use crate::s3::{MIN_PART_SIZE, S3};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use hyper::body::Body;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

pub const PART_SIZE: usize = 8 * 1024 * 1024;
/// So that the parts in memory stay small. Enough for files of 156 GiB, and for blocks twice as large as those of GitHub's
/// client.
const MAX_PART_SIZE: usize = 2 * PART_SIZE;
/// S3's limit.
const MAX_PARTS: u32 = 10_000;
/// How many part numbers are reserved for each large block, as blocks arrive in any order.
const PARTS_PER_BLOCK: u32 = 8;

/// Limits the memory used by all uploads together.
pub struct Buffers(Arc<Semaphore>);

impl Buffers {
    pub fn new(parts: usize) -> Self {
        Self(Arc::new(Semaphore::new(parts)))
    }

    async fn reserve(&self) -> OwnedSemaphorePermit {
        self.0.clone().acquire_owned().await.expect("the semaphore is never closed")
    }
}

pub struct Upload {
    s3: S3,
    bucket: Arc<Bucket>,
    buffers: Arc<Buffers>,
    pub object: String,
    id: OnceCell<String>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The positions of blocks whose ids don't tell, in the order in which they arrived.
    unknown: BTreeMap<String, u32>,
    /// The size of each block received, by its position.
    sizes: BTreeMap<u32, u64>,
    /// The ETags by part number.
    parts: BTreeMap<u32, String>,
    /// Small blocks that aren't uploaded yet.
    small: BTreeMap<u32, Bytes>,
    /// All small blocks before this one were uploaded, as `small_parts` parts.
    next_small: u32,
    small_parts: u32,
    has_large: bool,
    /// The number of blocks according to the list at the end.
    count: Option<u32>,
    failed: bool,
}

impl Upload {
    pub fn new(s3: S3, bucket: Arc<Bucket>, buffers: Arc<Buffers>, object: String) -> Self {
        Self { s3, bucket, buffers, object, id: OnceCell::new(), state: Mutex::default() }
    }

    /// The whole file in one request.
    pub async fn whole<B>(&self, body: B, size: u64) -> Result<()>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Display,
    {
        self.receive(0, body, size, MAX_PARTS).await?;
        self.state.lock().await.count = Some(1);
        Ok(())
    }

    pub async fn block<B>(&self, id: &str, body: B, size: u64) -> Result<()>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Display,
    {
        let position = self.state.lock().await.position(id)?;
        self.receive(position, body, size, PARTS_PER_BLOCK).await
    }

    /// The ids of all blocks, in order.
    pub async fn block_list(&self, ids: &[&str]) -> Result<()> {
        let mut state = self.state.lock().await;
        for (expected, id) in (0..).zip(ids) {
            if state.position(id)? != expected || !state.sizes.contains_key(&expected) {
                return Err(Error::new(format!("block {expected} is missing")));
            }
        }
        state.count = Some(u32::try_from(ids.len()).context(|| "too many blocks".into())?);
        Ok(())
    }

    /// Gives up on this upload, which [`Self::finish`] then reports.
    pub async fn fail(&self) {
        self.state.lock().await.failed = true;
    }

    async fn receive<B>(&self, position: u32, body: B, size: u64, max_parts: u32) -> Result<()>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Display,
    {
        if size < MIN_PART_SIZE as u64 {
            self.receive_small(position, body, size).await?;
        } else {
            self.receive_large(position, body, size, max_parts).await?;
        }
        self.state.lock().await.sizes.insert(position, size);
        Ok(())
    }

    async fn receive_small<B>(&self, position: u32, body: B, size: u64) -> Result<()>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Display,
    {
        let content = Reader::new(body).read(usize::try_from(size).context(|| "size of the block".into())?).await?;
        let (number, part) = {
            let mut state = self.state.lock().await;
            // Already uploaded, and sent again as the client didn't get our answer
            if position < state.next_small {
                return Ok(());
            }
            state.small.insert(position, content);
            let Some(part) = state.take_part() else { return Ok(()) };
            part
        };
        self.upload(number, part).await
    }

    async fn receive_large<B>(&self, position: u32, body: B, size: u64, max_parts: u32) -> Result<()>
    where
        B: Body<Data = Bytes> + Unpin,
        B::Error: Display,
    {
        self.state.lock().await.has_large = true;
        let (first, sizes) = large_parts(position, size, max_parts)?;
        let mut body = Reader::new(body);
        let mut uploads = JoinSet::new();
        for (number, size) in (first..).zip(sizes) {
            let permit = self.buffers.reserve().await;
            let part = body.read(size).await?;
            let (s3, bucket, object, id) =
                (self.s3.clone(), self.bucket.clone(), self.object.clone(), self.id().await?.to_owned());
            uploads.spawn(async move {
                let _permit = permit;
                Ok::<_, Error>((number, s3.put_part(&bucket, &object, &id, number, part).await?))
            });
        }
        while let Some(result) = uploads.join_next().await {
            let (number, etag) = result.context(|| "uploading a part".into())??;
            self.state.lock().await.parts.insert(number, etag);
        }
        Ok(())
    }

    /// Makes the entry available, unless something is missing.
    pub async fn finish(&self, size: Option<u64>) -> Result<u64> {
        let result = self.try_finish(size).await;
        if result.is_err() {
            self.abort().await;
        }
        result
    }

    async fn try_finish(&self, size: Option<u64>) -> Result<u64> {
        let (total, last_number, rest) = {
            let mut state = self.state.lock().await;
            let count = state.count.ok_or_else(|| Error::new("the upload isn't complete"))?;
            let total = state.sizes.values().sum::<u64>();
            if state.failed || state.sizes.len() != count as usize || size.is_some_and(|size| size != total) {
                return Err(Error::new(format!("the upload isn't complete: {total} bytes in {count} blocks")));
            }
            let small = std::mem::take(&mut state.small);
            // Only the last part may be small, so there can't be a small block between large ones
            if state.has_large && small.keys().any(|position| position + 1 != count) {
                return Err(Error::new("a block is too small"));
            }
            let number = if state.has_large { (count - 1) * PARTS_PER_BLOCK + 1 } else { state.small_parts + 1 };
            (total, number, concat(small.into_values()))
        };

        if self.id.get().is_none() {
            self.s3.put(&self.bucket, &self.object, rest).await?;
            return Ok(total);
        }
        if !rest.is_empty() {
            self.upload(last_number, rest).await?;
        }
        let state = self.state.lock().await;
        self.s3.complete_upload(&self.bucket, &self.object, self.id().await?, &state.parts).await?;
        Ok(total)
    }

    /// Without this, S3 would keep the parts until the bucket's lifecycle rule removes them.
    pub async fn abort(&self) {
        if let Some(id) = self.id.get()
            && let Err(e) = self.s3.abort_upload(&self.bucket, &self.object, id).await
        {
            crate::log!("{e}");
        }
    }

    async fn upload(&self, number: u32, part: Bytes) -> Result<()> {
        if number > MAX_PARTS {
            return Err(Error::new("the file is too large"));
        }
        let id = self.id().await?;
        let etag = self.s3.put_part(&self.bucket, &self.object, id, number, part).await?;
        self.state.lock().await.parts.insert(number, etag);
        Ok(())
    }

    /// Started with the first part, as small files don't need it.
    async fn id(&self) -> Result<&str> {
        self.id.get_or_try_init(|| self.s3.create_upload(&self.bucket, &self.object)).await.map(String::as_str)
    }
}

impl State {
    fn position(&mut self, id: &str) -> Result<u32> {
        if let Some(position) = position(id) {
            return Ok(position);
        }
        let next = u32::try_from(self.unknown.len()).context(|| "too many blocks".into())?;
        Ok(*self.unknown.entry(id.to_owned()).or_insert(next))
    }

    /// The next part made of small blocks, once there are enough consecutive ones.
    fn take_part(&mut self) -> Option<(u32, Bytes)> {
        let mut size = 0;
        let mut end = self.next_small;
        while size < PART_SIZE {
            size += self.small.get(&end)?.len();
            end += 1;
        }
        let blocks: Vec<Bytes> = (self.next_small..end).filter_map(|position| self.small.remove(&position)).collect();
        self.next_small = end;
        self.small_parts += 1;
        Some((self.small_parts, concat(blocks.into_iter())))
    }
}

/// The number of the first part of a large block, and the sizes of all of its parts.
fn large_parts(position: u32, size: u64, max_parts: u32) -> Result<(u32, Vec<usize>)> {
    let size = usize::try_from(size).context(|| "size of the block".into())?;
    let count = (size / PART_SIZE).clamp(1, max_parts as usize);
    if size.div_ceil(count) > MAX_PART_SIZE {
        return Err(Error::new("the file or one of its blocks is too large"));
    }
    let first = position.checked_mul(PARTS_PER_BLOCK).map(|number| number + 1);
    let first = first.filter(|first| *first as usize + count - 1 <= MAX_PARTS as usize);
    let first = first.ok_or_else(|| Error::new("the file is too large"))?;
    let mut sizes = vec![size / count; count];
    sizes[count - 1] += size % count;
    Ok((first, sizes))
}

/// The position of a block, from its id. `None` for other clients: they only send one block at a time.
fn position(id: &str) -> Option<u32> {
    let bytes = STANDARD.decode(id).ok()?;
    match bytes.len() {
        // GitHub's client: a UUID, followed by the position as text
        48 => std::str::from_utf8(&bytes[36..]).ok()?.parse().ok(),
        // Docker's: a UUID, followed by the position in binary
        64 => bytes[16..20].try_into().ok().map(u32::from_be_bytes),
        _ => None,
    }
}

/// Reads a body in pieces of given sizes, which don't end where the frames it arrives in do.
struct Reader<B> {
    body: B,
    rest: Bytes,
}

impl<B> Reader<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Display,
{
    fn new(body: B) -> Self {
        Self { body, rest: Bytes::new() }
    }

    async fn read(&mut self, size: usize) -> Result<Bytes> {
        let mut content = BytesMut::with_capacity(size);
        while content.len() < size {
            if self.rest.is_empty() {
                let frame = self.body.frame().await.ok_or_else(|| Error::new("the block is too short"))?;
                let frame = frame.context(|| "receiving a block".into())?;
                self.rest = frame.into_data().unwrap_or_default();
            }
            let length = self.rest.len().min(size - content.len());
            content.extend_from_slice(&self.rest.split_to(length));
        }
        Ok(content.freeze())
    }
}

fn concat(blocks: impl Iterator<Item = Bytes>) -> Bytes {
    let mut content = BytesMut::new();
    blocks.for_each(|block| content.extend_from_slice(&block));
    content.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let github = STANDARD.encode(format!("{}{:012}", "a".repeat(36), 7));
        assert_eq!(position(&github), Some(7));
        let mut docker = [1; 64];
        docker[16..20].copy_from_slice(&258_u32.to_be_bytes());
        assert_eq!(position(&STANDARD.encode(docker)), Some(258));
        for unknown in ["", "?", "AAAA", &STANDARD.encode("a".repeat(48))] {
            assert_eq!(position(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn unknown_ids_are_in_order_of_arrival() {
        let mut state = State::default();
        assert_eq!(["b", "a", "b", "c"].map(|id| state.position(id).unwrap()), [0, 1, 0, 2]);
    }

    #[test]
    fn parts_of_large_blocks() {
        const MIB: usize = 1024 * 1024;
        let parts = |position, size: usize| large_parts(position, size as u64, PARTS_PER_BLOCK).unwrap();
        assert_eq!(parts(0, 64 * MIB), (1, vec![8 * MIB; 8]));
        assert_eq!(parts(2, 64 * MIB), (17, vec![8 * MIB; 8]));
        assert_eq!(parts(1, 5 * MIB), (9, vec![5 * MIB]));
        assert_eq!(parts(0, 17 * MIB + 1), (1, vec![17 * MIB / 2, 17 * MIB / 2 + 1]));
        assert_eq!(parts(0, 128 * MIB), (1, vec![16 * MIB; 8]));
        assert!(large_parts(0, 128 * MIB as u64 + 1, PARTS_PER_BLOCK).is_err());
        assert!(large_parts(0, u64::MAX, MAX_PARTS).is_err());
        assert!(large_parts(1249, 64 * MIB as u64, PARTS_PER_BLOCK).is_ok());
        assert!(large_parts(1250, 64 * MIB as u64, PARTS_PER_BLOCK).is_err());
        assert!(large_parts(u32::MAX, 64 * MIB as u64, PARTS_PER_BLOCK).is_err());
        let (_, whole) = large_parts(0, 128 * MIB as u64, MAX_PARTS).unwrap();
        assert_eq!(whole.len(), 16);
    }

    #[test]
    fn small_blocks_become_parts_in_order() {
        const MIB: usize = 1024 * 1024;
        let mut state = State::default();
        let mut add = |position: u8| {
            state.small.insert(position.into(), Bytes::from(vec![position; MIB]));
            state.take_part()
        };
        // The first one arrives last
        assert!((1..=9).all(|position| add(position).is_none()));
        let (number, part) = add(0).unwrap();
        assert_eq!((number, part.len()), (1, 8 * MIB));
        assert!(part.chunks(MIB).zip(0..).all(|(block, position)| block.iter().all(|byte| *byte == position)));
        assert!((10..15).all(|position| add(position).is_none()));
        assert_eq!(add(15).map(|(number, part)| (number, part[0])), Some((2, 8)));
    }
}
