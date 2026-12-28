//! Ogg（Opus / Vorbis）のページウォークとコメントヘッダ抽出（仕様書 §6.4.3）。
//!
//! `OggS` キャプチャとセグメント表でページを歩き、パケットをシリアル番号ごとの
//! 論理ストリームに組み立てる。Opus は OpusHead の次のパケット（OpusTags）、
//! Vorbis は識別ヘッダの次のコメントヘッダ（0x03 "vorbis"）を対象とし、中身は
//! [`vorbis_comment`] へ渡す。連結（chained）を含む全ストリームを対象にする。
//!
//! 主経路で触れるのはページヘッダと、対象ストリームの識別ヘッダ・コメント
//! パケットまで。音声パケットはサイズで読み飛ばす。CRC は検証しない（読み取り
//! 専用のため）。走査バイト数と連結後のパケット長の上限は §6.4.0 に従う。

use crate::extract::{Format, ScanIncompleteReason};
use crate::record::{RecordView, Source};
use crate::vorbis_comment;

/// 走査バイト数の上限。§6.4.0。
const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;
/// 連結後のパケット長の上限。§6.4.0。
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;

const OGG_CAPTURE: &[u8; 4] = b"OggS";
const HEADER_LEN: usize = 27;

const CONTINUED: u8 = 0x01;

/// Ogg の走査結果。
pub struct OggScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// 1ページ分。
struct Page<'a> {
    header_type: u8,
    serial: u32,
    /// セグメント表（各値がそのままページ本体の区切り長）。
    lacing: &'a [u8],
    body: &'a [u8],
    end: usize,
}

fn read_page(bytes: &[u8], offset: usize) -> Option<Page<'_>> {
    let header = bytes.get(offset..offset.checked_add(HEADER_LEN)?)?;
    if &header[0..4] != OGG_CAPTURE {
        return None;
    }
    // バージョンは 0 のみ。
    if header[4] != 0 {
        return None;
    }
    let header_type = header[5];
    let serial = u32::from_le_bytes(header[14..18].try_into().ok()?);
    let segments = usize::from(header[26]);
    let table_start = offset.checked_add(HEADER_LEN)?;
    let lacing = bytes.get(table_start..table_start.checked_add(segments)?)?;
    let body_start = table_start.checked_add(segments)?;
    let body_len = lacing.iter().map(|value| usize::from(*value)).sum::<usize>();
    let body = bytes.get(body_start..body_start.checked_add(body_len)?)?;
    Some(Page {
        header_type,
        serial,
        lacing,
        body,
        end: body_start.checked_add(body_len)?,
    })
}

/// マジックバイトから Ogg かどうかを判定し、先頭ストリームの識別子で
/// [`Format::Opus`] と [`Format::Vorbis`] を分ける。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    if bytes.get(..4) != Some(OGG_CAPTURE.as_slice()) {
        return None;
    }
    match identify_first_packet(bytes)? {
        StreamKind::Opus => Some(Format::Opus),
        StreamKind::Vorbis => Some(Format::Vorbis),
        StreamKind::Unknown | StreamKind::Other => None,
    }
}

/// 先頭ストリームの最初のパケットを組み立てて種類を判定する。
fn identify_first_packet(bytes: &[u8]) -> Option<StreamKind> {
    let limit = bytes.len().min(MAX_SCAN_BYTES);
    let mut cursor = 0usize;
    let mut serial: Option<u32> = None;
    let mut partial: Vec<u8> = Vec::new();
    while cursor < limit {
        let page = read_page(bytes, cursor)?;
        let stream = *serial.get_or_insert(page.serial);
        if page.serial == stream {
            if page.header_type & CONTINUED == 0 && !partial.is_empty() {
                partial.clear();
            }
            let mut offset = 0usize;
            for lacing in page.lacing {
                let length = usize::from(*lacing);
                let chunk = page.body.get(offset..offset.checked_add(length)?)?;
                offset += length;
                if partial.len().checked_add(length)? > MAX_PACKET_BYTES {
                    return None;
                }
                partial.extend_from_slice(chunk);
                if *lacing < 255 {
                    return Some(classify(&partial));
                }
            }
        }
        if page.end <= cursor {
            return None;
        }
        cursor = page.end;
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamKind {
    Unknown,
    Opus,
    Vorbis,
    Other,
}

fn classify(packet: &[u8]) -> StreamKind {
    if packet.starts_with(b"OpusHead") {
        StreamKind::Opus
    } else if packet.len() >= 7 && packet[0] == 0x01 && &packet[1..7] == b"vorbis" {
        StreamKind::Vorbis
    } else {
        StreamKind::Other
    }
}

/// Ogg を走査する。Ogg でなければ None。
pub fn scan(bytes: &[u8]) -> Option<OggScan> {
    let format = detect(bytes)?;
    let mut walker = Walker {
        records: Vec::new(),
        incomplete: None,
        record_limit_reached: false,
        stopped_by_limit: false,
        streams: Vec::new(),
        stream_index: std::collections::HashMap::new(),
        next_stream_index: 0,
    };
    let mut cursor = 0usize;
    loop {
        if cursor >= bytes.len() {
            break;
        }
        if cursor >= MAX_SCAN_BYTES {
            // 走査バイト数の上限。以降のページは読まない。
            walker.stopped_by_limit = true;
            walker.mark(ScanIncompleteReason::LimitReached);
            break;
        }
        let Some(page) = read_page(bytes, cursor) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        walker.handle_page(&page);
        if page.end <= cursor {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
        cursor = page.end;
        if walker.record_limit_reached {
            // ファイルあたりのレコード総数上限。以後のページを打ち切る。
            walker.stopped_by_limit = true;
            break;
        }
    }
    walker.finish();
    Some(OggScan {
        format,
        records: walker.records,
        incomplete: walker.incomplete,
    })
}

/// ストリームごとの状態。
struct StreamState {
    /// `detail` の `stream=<連番>`（0 始まり）。
    index: usize,
    kind: StreamKind,
    /// 受け取ったパケット数。
    packets: usize,
    /// 組み立て中のパケット。
    partial: Vec<u8>,
    /// このストリームの走査を終えたか（音声パケットは読み飛ばす）。
    done: bool,
}

struct Walker {
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    /// レコード総数上限で打ち切ったか。
    record_limit_reached: bool,
    /// 上限（走査バイト数またはレコード総数）で走査を止めたか。
    stopped_by_limit: bool,
    streams: Vec<(u32, StreamState)>,
    /// シリアル番号から `streams` の位置を引く索引（ページあたり定数時間）。
    stream_index: std::collections::HashMap<u32, usize>,
    next_stream_index: usize,
}

impl Walker {
    fn mark(&mut self, reason: ScanIncompleteReason) {
        self.incomplete = crate::extract::merge_incomplete(self.incomplete, Some(reason));
    }

    /// レコードを1件追加する。上限に達していたら未完を立てて false。
    fn push_record(&mut self, record: RecordView<'static>) -> bool {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.record_limit_reached = true;
            self.mark(ScanIncompleteReason::LimitReached);
            return false;
        }
        self.records.push(record);
        true
    }

    /// まとめて追加する。上限で打ち切った場合は false。
    fn extend_records(&mut self, records: Vec<RecordView<'static>>) -> bool {
        for record in records {
            if !self.push_record(record) {
                return false;
            }
        }
        true
    }

    fn stream_position(&mut self, serial: u32, beginning_of_stream: bool) -> usize {
        if let Some(position) = self.stream_index.get(&serial).copied() {
            if beginning_of_stream
                && (self.streams[position].1.packets > 0 || self.streams[position].1.done)
            {
                // 完了したストリームと同じシリアルで開始ページが再出現した場合は、
                // 連結された新しい論理ストリームとして扱う。
                return self.push_stream(serial);
            }
            return position;
        }
        self.push_stream(serial)
    }

    fn push_stream(&mut self, serial: u32) -> usize {
        let index = self.next_stream_index;
        self.next_stream_index += 1;
        self.streams.push((
            serial,
            StreamState {
                index,
                kind: StreamKind::Unknown,
                packets: 0,
                partial: Vec::new(),
                done: false,
            },
        ));
        let position = self.streams.len() - 1;
        self.stream_index.insert(serial, position);
        position
    }

    fn handle_page(&mut self, page: &Page<'_>) {
        let beginning_of_stream = page.header_type & 0x02 != 0;
        let position = self.stream_position(page.serial, beginning_of_stream);
        if self.streams[position].1.done {
            return;
        }
        if page.header_type & CONTINUED == 0 && !self.streams[position].1.partial.is_empty() {
            // 継続フラグの無いページで途中のパケットが残っている＝切り詰め。
            self.mark(ScanIncompleteReason::StructureUnresolved);
            self.streams[position].1.partial.clear();
        }
        let mut offset = 0usize;
        for lacing in page.lacing {
            let length = usize::from(*lacing);
            let Some(chunk) = page.body.get(offset..offset.saturating_add(length)) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            offset += length;
            if self.streams[position]
                .1
                .partial
                .len()
                .saturating_add(length)
                > MAX_PACKET_BYTES
            {
                self.mark(ScanIncompleteReason::LimitReached);
                let state = &mut self.streams[position].1;
                state.done = true;
                state.partial.clear();
                return;
            }
            self.streams[position].1.partial.extend_from_slice(chunk);
            if *lacing < 255 {
                let packet = std::mem::take(&mut self.streams[position].1.partial);
                self.handle_packet(position, packet);
                if self.streams[position].1.done {
                    return;
                }
            }
        }
    }

    fn handle_packet(&mut self, position: usize, packet: Vec<u8>) {
        let packets = self.streams[position].1.packets;
        self.streams[position].1.packets = packets + 1;
        match packets {
            0 => {
                let kind = classify(&packet);
                self.streams[position].1.kind = kind;
                if kind == StreamKind::Other {
                    // 対象外のストリーム。以降はサイズで読み飛ばす。
                    self.streams[position].1.done = true;
                }
            }
            1 => {
                let kind = self.streams[position].1.kind;
                let index = self.streams[position].1.index;
                let prefix = [format!("stream={index}")];
                match kind {
                    StreamKind::Opus => match packet.strip_prefix(b"OpusTags") {
                        Some(payload) => self.emit_comment(payload, &prefix),
                        None => {
                            self.mark(ScanIncompleteReason::StructureUnresolved);
                        }
                    },
                    StreamKind::Vorbis => {
                        if packet.len() >= 7 && packet[0] == 0x03 && &packet[1..7] == b"vorbis" {
                            self.emit_comment(&packet[7..], &prefix);
                        } else {
                            self.mark(ScanIncompleteReason::StructureUnresolved);
                        }
                    }
                    _ => {}
                }
                self.streams[position].1.done = true;
            }
            _ => {
                self.streams[position].1.done = true;
            }
        }
    }

    fn emit_comment(&mut self, payload: &[u8], prefix: &[String]) {
        let parsed = vorbis_comment::parse(payload, Source::OggComment, prefix, false);
        self.extend_records(parsed.records);
        if let Some(reason) = parsed.incomplete {
            self.mark(reason);
        }
    }

    /// 走査の終了処理。対象ストリームのコメントに到達できなかった場合は未完。
    fn finish(&mut self) {
        if self.stopped_by_limit {
            // 上限で止めた場合、未到達ストリームを構造未解決にしない。
            return;
        }
        let unreached = self.streams.iter().any(|(_, state)| {
            if state.done {
                return false;
            }
            // 識別ヘッダまでは読めたがコメントに届いていない、または識別ヘッダ自体が
            // パケットの途中で切れている（種別が未判定のまま）。
            matches!(state.kind, StreamKind::Opus | StreamKind::Vorbis)
                || !state.partial.is_empty()
                || state.packets == 0
        });
        if unreached {
            self.mark(ScanIncompleteReason::StructureUnresolved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{detect, read_page, scan, OggScan, Page, Walker, MAX_PACKET_BYTES, MAX_SCAN_BYTES};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::Source;

    // ---- 合成フィクスチャ ----

    /// 1パケット分のセグメント表（255 バイトごとに区切り、最後は 255 未満）。
    fn lacing_for(length: usize) -> Vec<u8> {
        let mut values = Vec::new();
        let mut rest = length;
        loop {
            if rest >= 255 {
                values.push(255);
                rest -= 255;
                if rest == 0 {
                    values.push(0);
                    break;
                }
            } else {
                values.push(rest as u8);
                break;
            }
        }
        values
    }

    fn page(serial: u32, header_type: u8, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(header_type);
        out.extend_from_slice(&[0u8; 8]); // granule
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]); // sequence
        out.extend_from_slice(&[0u8; 4]); // checksum（検証しない）
        out.push(lacing.len() as u8);
        out.extend_from_slice(lacing);
        out.extend_from_slice(body);
        out
    }

    fn packet_page(serial: u32, header_type: u8, packets: &[&[u8]]) -> Vec<u8> {
        let mut lacing = Vec::new();
        let mut body = Vec::new();
        for packet in packets {
            lacing.extend_from_slice(&lacing_for(packet.len()));
            body.extend_from_slice(packet);
        }
        page(serial, header_type, &lacing, &body)
    }

    fn comment_payload(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        payload.extend_from_slice(vendor.as_bytes());
        payload.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            payload.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            payload.extend_from_slice(entry.as_bytes());
        }
        payload
    }

    fn opus_head() -> Vec<u8> {
        let mut packet = b"OpusHead".to_vec();
        packet.extend_from_slice(&[1, 2, 0x38, 1, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        packet
    }

    fn opus_tags(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut packet = b"OpusTags".to_vec();
        packet.extend_from_slice(&comment_payload(vendor, entries));
        packet
    }

    fn vorbis_id() -> Vec<u8> {
        let mut packet = vec![0x01];
        packet.extend_from_slice(b"vorbis");
        packet.extend_from_slice(&[0u8; 23]);
        packet
    }

    fn vorbis_comment(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut packet = vec![0x03];
        packet.extend_from_slice(b"vorbis");
        packet.extend_from_slice(&comment_payload(vendor, entries));
        packet
    }

    fn opus_file(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut file = packet_page(0x1000, 0x02, &[&opus_head()]);
        file.extend_from_slice(&packet_page(0x1000, 0, &[&opus_tags(vendor, entries)]));
        file.extend_from_slice(&packet_page(0x1000, 0x04, &[&[0u8; 8]]));
        file
    }

    fn vorbis_file(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut file = packet_page(0x2000, 0x02, &[&vorbis_id()]);
        file.extend_from_slice(&packet_page(
            0x2000,
            0,
            &[&vorbis_comment(vendor, entries)],
        ));
        file.extend_from_slice(&packet_page(0x2000, 0x04, &[&[0u8; 8]]));
        file
    }

    fn bodies(scan: &OggScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn details(scan: &OggScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.detail.as_deref())
            .collect()
    }

    // ---- 形式判定 ----

    #[test]
    fn detect_reports_opus_and_vorbis_from_the_first_packet() {
        assert_eq!(detect(&opus_file("v", &[])), Some(Format::Opus));
        assert_eq!(detect(&vorbis_file("v", &[])), Some(Format::Vorbis));

        // 未知のストリームは Ogg でも対象外。
        let unknown = packet_page(1, 0x02, &[b"Speex   "]);
        assert_eq!(detect(&unknown), None);
        assert_eq!(detect(b"Ogg"), None);
        assert_eq!(detect(b"fLaC"), None);
        assert_eq!(detect(b""), None);
    }

    // ---- Opus / Vorbis ----

    #[test]
    fn reads_opus_tags_and_marks_the_stream() {
        let file = opus_file(
            "Lavf62.12.102",
            &["prompt=a cat", "workflow={\"nodes\":[]}"],
        );
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.format, Format::Opus);
        assert_eq!(
            bodies(&scan),
            ["Lavf62.12.102", "a cat", "{\"nodes\":[]}"]
        );
        assert_eq!(
            details(&scan),
            [
                Some("stream=0"),
                Some("stream=0"),
                Some("stream=0")
            ]
        );
        assert!(scan
            .records
            .iter()
            .all(|record| record.source == Source::OggComment));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn reads_vorbis_comment_header() {
        let file = vorbis_file("Lavf62.12.102", &["prompt=a vorbis prompt"]);
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.format, Format::Vorbis);
        assert_eq!(bodies(&scan), ["Lavf62.12.102", "a vorbis prompt"]);
        assert_eq!(scan.records[1].label, "prompt");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn continued_packets_are_joined_across_pages() {
        // コメントパケットを 2 ページに分割する。継続するページのセグメント表は
        // 255 だけで終わり（＝パケットが終端しない）、次ページが継続フラグ付き。
        let long_prompt = "a".repeat(400);
        let mut packet = b"OpusTags".to_vec();
        packet.extend_from_slice(&comment_payload("vendor", &[&format!("prompt={long_prompt}")]));
        assert!(packet.len() > 255);
        let first = &packet[..255];
        let second = &packet[255..];
        let mut file = packet_page(0x3000, 0x02, &[&opus_head()]);
        file.extend_from_slice(&page(0x3000, 0, &[255u8], first));
        file.extend_from_slice(&page(0x3000, 0x01, &lacing_for(second.len()), second));
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.records.len(), 2);
        assert_eq!(bodies(&scan), ["vendor", long_prompt.as_str()]);
        assert_eq!(scan.incomplete, None);
    }

    fn new_walker() -> Walker {
        Walker {
            records: Vec::new(),
            incomplete: None,
            record_limit_reached: false,
            stopped_by_limit: false,
            streams: Vec::new(),
            stream_index: std::collections::HashMap::new(),
            next_stream_index: 0,
        }
    }

    fn feed_packet(walker: &mut Walker, serial: u32, first_header: u8, packet: &[u8]) {
        let lacing = lacing_for(packet.len());
        let mut offset = 0usize;
        let mut index = 0usize;
        let mut first = true;
        while index < lacing.len() {
            let take = (lacing.len() - index).min(255);
            let segments = &lacing[index..index + take];
            let body_len: usize = segments.iter().map(|value| usize::from(*value)).sum();
            let body = &packet[offset..offset + body_len];
            let page = Page {
                header_type: if first { first_header } else { 0x01 },
                serial,
                lacing: segments,
                body,
                end: 0,
            };
            walker.handle_page(&page);
            offset += body_len;
            index += take;
            first = false;
        }
    }

    #[test]
    fn packet_at_the_packet_limit_is_read() {
        // OpusTags パケット全体（マジック含む）がちょうど 64 MiB。
        let mut packet = b"OpusTags".to_vec();
        let vendor = b"v";
        packet.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        packet.extend_from_slice(vendor);
        packet.extend_from_slice(&1u32.to_le_bytes());
        let value_len = MAX_PACKET_BYTES - 8 - 4 - vendor.len() - 4 - 4 - 2;
        let entry_len = value_len + 2;
        packet.extend_from_slice(&(entry_len as u32).to_le_bytes());
        packet.extend_from_slice(b"K=");
        packet.resize(MAX_PACKET_BYTES, b'x');
        assert_eq!(packet.len(), MAX_PACKET_BYTES);

        let mut walker = new_walker();
        let head = opus_head();
        feed_packet(&mut walker, 0x3000, 0x02, &head);
        feed_packet(&mut walker, 0x3000, 0x00, &packet);
        walker.finish();
        assert_eq!(walker.records.len(), 2);
        assert_eq!(walker.records[0].keyword.as_deref(), Some("vendor"));
        assert_eq!(walker.records[1].keyword.as_deref(), Some("K"));
        assert_eq!(walker.records[1].body.len(), value_len);
        assert_eq!(walker.incomplete, None);
    }

    #[test]
    fn packet_over_the_packet_limit_marks_done_and_keeps_later_streams() {
        let packet = vec![0u8; MAX_PACKET_BYTES + 1];
        let mut walker = new_walker();
        let head = opus_head();
        feed_packet(&mut walker, 0x3000, 0x02, &head);
        feed_packet(&mut walker, 0x3000, 0x00, &packet);
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));
        // 上限超過したストリームは done になり、同シリアルの後続パケットを読まない。
        assert!(walker.streams[0].1.done);
        let before = walker.records.len();
        let skipped = opus_tags("vendor-skip", &["prompt=skipped"]);
        feed_packet(&mut walker, 0x3000, 0x00, &skipped);
        assert_eq!(walker.records.len(), before);
        assert!(walker
            .records
            .iter()
            .all(|record| record.body.as_ref() != "skipped"));

        // 同じシリアルでも BOS で始まる場合は新しい論理ストリーム（連結 Ogg）として読む。
        let head_reused = opus_head();
        feed_packet(&mut walker, 0x3000, 0x02, &head_reused);
        let reused_tags = opus_tags("vendor-reused", &["prompt=bos-kept"]);
        feed_packet(&mut walker, 0x3000, 0x00, &reused_tags);
        assert!(walker
            .records
            .iter()
            .any(|record| record.body.as_ref() == "bos-kept"));

        // 別ストリームも読む。
        let head2 = opus_head();
        feed_packet(&mut walker, 0x4000, 0x02, &head2);
        let tags = opus_tags("vendor2", &["prompt=kept"]);
        feed_packet(&mut walker, 0x4000, 0x00, &tags);
        walker.finish();
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert!(walker
            .records
            .iter()
            .any(|record| record.body.as_ref() == "kept"));
    }

    #[test]
    fn structure_reason_wins_over_record_limit_in_real_scan() {
        // 壊れたコメントを持つストリーム（構造未解決）＋レコード総数上限に達する4ストリーム。
        let mut file = packet_page(0x1000, 0x02, &[&opus_head()]);
        file.extend_from_slice(&packet_page(0x1000, 0x00, &[b"BadTags"]));
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let tags = opus_tags("vendor", &refs);
        for index in 0..4u32 {
            let serial = 0x7000 + index;
            file.extend_from_slice(&packet_page(serial, 0x02, &[&opus_head()]));
            file.extend_from_slice(&packet_page(serial, 0x00, &[&tags]));
        }
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn byte_limit_stop_is_wired_to_stopped_by_limit() {
        let mut file = packet_page(0x3000, 0x02, &[&opus_head()]);
        let tags = opus_tags("vendor", &["prompt=a cat"]);
        file.extend_from_slice(&packet_page(0x3000, 0x00, &[&tags]));
        // 未完了ストリーム（OpusHead のみ）を残す。
        file.extend_from_slice(&packet_page(0x4000, 0x02, &[&opus_head()]));
        // 対象外ストリームのページで 64 MB を超えるまで埋める。
        file.extend_from_slice(&packet_page(0x7777, 0x00, &[b"Speex header"]));
        let chunk = vec![0u8; 255 * 200];
        let lacing = vec![255u8; 200];
        while file.len() <= MAX_SCAN_BYTES + chunk.len() {
            file.extend_from_slice(&page(0x7777, 0x00, &lacing, &chunk));
        }
        let scan = scan(&file).expect("ogg");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert_ne!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn record_limit_stop_is_wired_to_stopped_by_limit() {
        let mut file = packet_page(0x9000, 0x02, &[&opus_head()]);
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let tags = opus_tags("vendor", &refs);
        for index in 0..4u32 {
            let serial = 0x7000 + index;
            file.extend_from_slice(&packet_page(serial, 0x02, &[&opus_head()]));
            file.extend_from_slice(&packet_page(serial, 0x00, &[&tags]));
        }
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert_ne!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn mark_priority_and_limit_stop_do_not_mark_unreached_streams_as_unresolved() {
        let mut walker = new_walker();
        walker.mark(ScanIncompleteReason::LimitReached);
        walker.mark(ScanIncompleteReason::StructureUnresolved);
        assert_eq!(
            walker.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        let mut walker = new_walker();
        walker.mark(ScanIncompleteReason::FallbackNotFound);
        walker.mark(ScanIncompleteReason::LimitReached);
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));

        let mut walker = new_walker();
        walker.mark(ScanIncompleteReason::StructureUnresolved);
        walker.mark(ScanIncompleteReason::LimitReached);
        assert_eq!(
            walker.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        let mut walker = new_walker();
        let head = opus_head();
        feed_packet(&mut walker, 0x3000, 0x02, &head);
        walker.stopped_by_limit = true;
        walker.mark(ScanIncompleteReason::LimitReached);
        walker.finish();
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));

        let mut eof_walker = new_walker();
        let head = opus_head();
        feed_packet(&mut eof_walker, 0x3000, 0x02, &head);
        eof_walker.finish();
        assert_eq!(
            eof_walker.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn chained_streams_are_all_read_with_their_own_index() {
        let mut file = opus_file("opus vendor", &["prompt=first stream"]);
        file.extend_from_slice(&vorbis_file("vorbis vendor", &["prompt=second stream"]));
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.format, Format::Opus);
        assert_eq!(
            bodies(&scan),
            ["opus vendor", "first stream", "vorbis vendor", "second stream"]
        );
        assert_eq!(
            details(&scan),
            [
                Some("stream=0"),
                Some("stream=0"),
                Some("stream=1"),
                Some("stream=1")
            ]
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn non_target_streams_are_skipped_without_records() {
        // Opus と、対象外のストリーム（Speex 風）の同時多重。
        let mut file = opus_file("vendor", &["prompt=opus stream"]);
        file.extend_from_slice(&packet_page(0x4000, 0x02, &[b"Speex   header"]));
        file.extend_from_slice(&packet_page(0x4000, 0, &[b"more speex data"]));
        let scan = scan(&file).expect("ogg");
        assert_eq!(bodies(&scan), ["vendor", "opus stream"]);
        assert_eq!(details(&scan), [Some("stream=0"), Some("stream=0")]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn truncation_before_the_comment_is_reported_incomplete() {
        let mut file = packet_page(0x5000, 0x02, &[&opus_head()]);
        // コメントパケットの途中で切る。
        let packet = opus_tags("vendor", &["prompt=a cat"]);
        let partial = &packet[..10];
        file.extend_from_slice(&page(0x5000, 0, &lacing_for(packet.len()), partial));
        let scan = scan(&file).expect("ogg");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_broken_page_header_is_reported_incomplete_but_keeps_records() {
        let mut file = opus_file("vendor", &["prompt=a cat"]);
        file.extend_from_slice(b"NOTOGGS");
        let scan = scan(&file).expect("ogg");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn scan_byte_limit_stops_the_walk_as_incomplete() {
        let mut file = opus_file("vendor", &["prompt=a cat"]);
        // 64 MB を超えるまでパディング相当のページを積む（同一ストリームは既に完了）。
        let chunk = vec![0u8; 255 * 200];
        let lacing = vec![255u8; 200];
        // 上限を確実に超えるまで積む（1 ページ分の余裕を足す）。
        while file.len() <= MAX_SCAN_BYTES + chunk.len() {
            file.extend_from_slice(&page(0x1000, 0, &lacing, &chunk));
        }
        let scan = scan(&file).expect("ogg");
        assert_eq!(bodies(&scan), ["vendor", "a cat"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn many_distinct_streams_are_indexed_without_quadratic_scanning() {
        // シリアル番号がすべて異なる小ページを大量に並べる。線形探索だと
        // ページ数×ストリーム数の比較になり、この規模では事実上終わらない。
        let pages = 60_000u32;
        let mut file = packet_page(0, 0x02, &[&opus_head()]);
        for serial in 1..=pages {
            file.extend_from_slice(&page(serial, 0, &[1], &[0x00]));
        }
        let started = std::time::Instant::now();
        let scan = scan(&file).expect("ogg");
        let elapsed = started.elapsed();
        assert!(scan.records.is_empty() || scan.records.len() == 0);
        assert!(
            elapsed.as_secs() < 10,
            "stream lookup took {elapsed:?} for {pages} pages"
        );
    }

    #[test]
    fn a_truncated_identification_header_of_a_later_stream_is_incomplete() {
        // 2 番目のチェーンの先頭パケット（OpusHead）が途中で切れている。
        let mut file = opus_file("vendor", &["prompt=first"]);
        // lacing 255 のみ＝パケットが終端しないまま次ページが無い。
        let mut body = b"Opus".to_vec();
        body.resize(255, 0);
        file.extend_from_slice(&page(0x6000, 0x02, &[255], &body));
        let scan = scan(&file).expect("ogg");
        assert_eq!(bodies(&scan), ["vendor", "first"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn chained_streams_reusing_a_serial_number_are_both_read() {
        // 同じシリアル番号で Opus と Vorbis を連結する。
        let mut file = opus_file("opus vendor", &["prompt=opus"]);
        file.extend_from_slice(&vorbis_file("vorbis vendor", &["prompt=vorbis"]));
        let scan = scan(&file).expect("ogg");
        assert_eq!(
            bodies(&scan),
            ["opus vendor", "opus", "vorbis vendor", "vorbis"]
        );
        assert_eq!(
            details(&scan),
            [
                Some("stream=0"),
                Some("stream=0"),
                Some("stream=1"),
                Some("stream=1")
            ]
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn record_total_limit_is_reported_incomplete() {
        // 1 ストリームあたり 4096 エントリのコメントを連結し、ファイル全体の上限
        // 16384 件に達したら打ち切る。5 ストリーム目は読まない。
        let entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let tags_packet = opus_tags("vendor", &refs);
        let mut file = Vec::new();
        for index in 0..4u32 {
            let serial = 0x7000 + index;
            file.extend_from_slice(&packet_page(serial, 0x02, &[&opus_head()]));
            file.extend_from_slice(&packet_page(serial, 0, &[&tags_packet]));
        }
        let marker_packet = opus_tags("vendor", &["MARKER=kept"]);
        file.extend_from_slice(&packet_page(0x8000, 0x02, &[&opus_head()]));
        file.extend_from_slice(&packet_page(0x8000, 0, &[&marker_packet]));
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.records.len(), 16384);
        assert!(scan.records.iter().all(|record| record.keyword.as_deref() != Some("MARKER")));
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn record_total_limit_exactly_completes() {
        // 3 ストリーム（各 4097 件）＋4 ストリーム目 4093 件でちょうど 16384 件。
        let full_entries: Vec<String> = (0..4096).map(|index| format!("K{index}=v")).collect();
        let full_refs: Vec<&str> = full_entries.iter().map(String::as_str).collect();
        let full_packet = opus_tags("vendor", &full_refs);
        let tail_entries: Vec<String> = (0..4092).map(|index| format!("T{index}=v")).collect();
        let tail_refs: Vec<&str> = tail_entries.iter().map(String::as_str).collect();
        let tail_packet = opus_tags("vendor", &tail_refs);
        let mut file = Vec::new();
        for index in 0..3u32 {
            let serial = 0x7000 + index;
            file.extend_from_slice(&packet_page(serial, 0x02, &[&opus_head()]));
            file.extend_from_slice(&packet_page(serial, 0, &[&full_packet]));
        }
        file.extend_from_slice(&packet_page(0x8000, 0x02, &[&opus_head()]));
        file.extend_from_slice(&packet_page(0x8000, 0, &[&tail_packet]));
        let scan = scan(&file).expect("ogg");
        assert_eq!(scan.records.len(), 3 * 4097 + 4093);
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn truncated_inputs_never_panic() {
        let file = opus_file("vendor", &["prompt=a cat", "workflow={}"]);
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
            let _ = detect(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let _ = scan(&garbage);
        let mut with_capture = b"OggS".to_vec();
        with_capture.extend_from_slice(&garbage);
        let _ = scan(&with_capture);
    }

    #[test]
    fn page_reader_rejects_short_or_mislabelled_pages() {
        assert!(read_page(b"OggS", 0).is_none());
        assert!(read_page(b"NOGS\x00\x00", 0).is_none());
        let mut bad_version = page(1, 0x02, &[0], &[]);
        bad_version[4] = 1;
        assert!(read_page(&bad_version, 0).is_none());
    }
}
