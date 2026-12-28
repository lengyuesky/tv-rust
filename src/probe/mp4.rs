use axum::http::{HeaderMap, HeaderValue, StatusCode};
use tokio::time::{Duration, Instant, timeout_at};

use super::{App, SAMPLE_BYTES, Sample, net};

#[cfg(test)]
mod tests;

const MAX_MOOV_BYTES: u64 = 4 * 1024 * 1024;
const MAX_REQUESTS: usize = 5;
const MAX_BOXES: usize = 32;

pub(super) async fn samples(
    app: &App,
    url: &str,
    size: u64,
    headers: &HeaderMap,
    prefix: &[u8],
    deadline: Instant,
) -> Vec<Sample> {
    let mut samples = Vec::new();
    let now = Instant::now();
    // 部分源会忽略从零起始的 Range，此时首段由 Content-Length 和本地限长确定。
    if deadline <= now || prefix.is_empty() || size <= prefix.len() as u64 {
        return samples;
    }
    if headers.contains_key("content-range")
        && content_range(headers) != Some((0, prefix.len() as u64 - 1, size))
    {
        return samples;
    }
    let mut ranges = Ranges::new(app, url, size, headers);
    let deadline = deadline.min(now + Duration::from_secs(3));
    let offset = size - SAMPLE_BYTES;
    if let Ok(Some(bytes)) = timeout_at(deadline, ranges.read(offset, SAMPLE_BYTES)).await
        && overlaps_match(offset, &bytes, &[(0, prefix)])
    {
        samples.push((offset, bytes));
        if offset <= prefix.len() as u64 {
            return samples;
        }
    }
    if let Ok(Some(metadata)) = timeout_at(deadline, ranges.metadata(prefix, samples.first())).await
    {
        samples.extend(metadata);
    }
    samples
}

struct Ranges<'a> {
    app: &'a App,
    url: &'a str,
    size: u64,
    etag: Option<&'a HeaderValue>,
    requests: usize,
}

impl<'a> Ranges<'a> {
    fn new(app: &'a App, url: &'a str, size: u64, headers: &'a HeaderMap) -> Self {
        Self {
            app,
            url,
            size,
            etag: headers.get("etag").filter(|value| {
                let value = value.as_bytes();
                value.len() >= 2 && value.first() == Some(&b'"') && value.last() == Some(&b'"')
            }),
            requests: 0,
        }
    }

    async fn read(&mut self, offset: u64, length: u64) -> Option<Vec<u8>> {
        let end = offset.checked_add(length.checked_sub(1)?)?;
        if self.requests == MAX_REQUESTS || end >= self.size || length > MAX_MOOV_BYTES {
            return None;
        }
        self.requests += 1;
        let mut headers = HeaderMap::new();
        headers.insert("range", format!("bytes={offset}-{end}").parse().ok()?);
        if let Some(etag) = self.etag {
            headers.insert("if-range", etag.clone());
        }
        let response = net::original_range(self.app, self.url, &headers)
            .await
            .ok()?;
        let headers = response.headers();
        if response.status() != StatusCode::PARTIAL_CONTENT
            || response.url().as_str() != self.url
            || content_range(headers) != Some((offset, end, self.size))
            || headers
                .get("content-encoding")
                .is_some_and(|v| v != "identity")
            || self
                .etag
                .is_some_and(|etag| headers.get("etag").is_some_and(|actual| actual != etag))
        {
            return None;
        }
        let bytes = net::bytes(response, length as usize, false).await.ok()?;
        (bytes.len() as u64 == length).then_some(bytes)
    }

    async fn metadata(&mut self, prefix: &[u8], tail: Option<&Sample>) -> Option<Vec<Sample>> {
        let sources = [
            (0, prefix),
            tail.map_or((0, &[][..]), |(at, b)| (*at, b.as_slice())),
        ];
        let mut offset = 0;
        let mut samples = Vec::new();
        // 按顶层 box 的声明长度跳过 mdat。只补本地稀疏文件缺失的 box 头及完整 moov。
        for _ in 0..MAX_BOXES {
            let remaining = self.size - offset;
            let known = sources
                .iter()
                .filter_map(|(at, bytes)| {
                    let index = usize::try_from(offset.checked_sub(*at)?).ok()?;
                    bytes.get(index..)
                })
                .max_by_key(|bytes| bytes.len())
                .unwrap_or_default();
            let (kind, size) = match box_header(known, remaining) {
                Some(header) => header,
                None if known.len() < 16 && remaining >= 8 => {
                    let header = self.read(offset, remaining.min(16)).await?;
                    if !overlaps_match(offset, &header, &sources) {
                        return None;
                    }
                    let parsed = box_header(&header, remaining)?;
                    samples.push((offset, header));
                    parsed
                }
                None => return None,
            };
            if kind == *b"moov" {
                if known.len() as u64 >= size {
                    return Some(samples);
                }
                let bytes = self.read(offset, size).await?;
                let header_matches = samples.last().is_none_or(|(at, header)| {
                    overlaps_match(offset, &bytes, &[(*at, header.as_slice())])
                });
                if !header_matches
                    || !overlaps_match(offset, &bytes, &sources)
                    || box_header(&bytes, remaining) != Some((kind, size))
                {
                    return None;
                }
                samples.push((offset, bytes));
                return Some(samples);
            }
            offset += size;
        }
        None
    }
}

fn content_range(headers: &HeaderMap) -> Option<(u64, u64, u64)> {
    let value = headers.get("content-range")?.to_str().ok()?;
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

fn box_header(bytes: &[u8], remaining: u64) -> Option<([u8; 4], u64)> {
    let size = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
    let kind = bytes.get(4..8)?.try_into().ok()?;
    let (header, size) = match size {
        0 => (8, remaining),
        1 => (16, u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)),
        size => (8, u64::from(size)),
    };
    (header <= size && size <= remaining).then_some((kind, size))
}

fn overlaps_match(offset: u64, bytes: &[u8], sources: &[(u64, &[u8])]) -> bool {
    sources.iter().all(|&(at, known)| {
        let start = offset.max(at);
        let end = (offset + bytes.len() as u64).min(at + known.len() as u64);
        start >= end
            || bytes[(start - offset) as usize..(end - offset) as usize]
                == known[(start - at) as usize..(end - at) as usize]
    })
}
