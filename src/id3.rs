//! ID3v2 のフレーム走査（仕様書 §6.4.4）。
//!
//! 対象は 2.4 / 2.3 / 2.2。タグヘッダのサイズは全版 synchsafe、フレームサイズは
//! 2.2 が3バイト通常バイナリ、2.3 が4バイト通常バイナリ、2.4 が4バイト synchsafe。
//!
//! この時点で扱うのはタグ全体の走査とテキスト系フレームの復号まで。2.4 の
//! 非準拠サイズ書きの読み直し、フレーム圧縮フラグの zlib 解凍、末尾フッタ配置、
//! WAV / AIFF の `id3 ` チャンクからの共用は後続の対応に含める。

use std::borrow::Cow;

use crate::av_keys;
use crate::extract::ScanIncompleteReason;
use crate::record::{DetailTokens, RecordView, Source};

/// メタデータブロック1個の上限（タグ全体）。§6.4.0。
pub(crate) const MAX_TAG_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
pub(crate) const MAX_FRAMES: usize = 4096;

const HEADER_LEN: usize = 10;

/// ID3v2 の走査結果。
pub struct Id3Scan {
    pub records: Vec<RecordView<'static>>,
    pub incomplete: Option<ScanIncompleteReason>,
}

/// `ID3` で始まるタグの総バイト長（10バイトヘッダとフッタを含む）。
///
/// サイズ欄が不正（synchsafe でない）場合は None。
pub fn tag_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < HEADER_LEN || &bytes[0..3] != b"ID3" {
        return None;
    }
    let size = synchsafe(&bytes[6..10])?;
    let flags = bytes[5];
    let footer = if bytes[3] == 4 && flags & 0x10 != 0 {
        10
    } else {
        0
    };
    HEADER_LEN.checked_add(size)?.checked_add(footer)
}

/// `ID3` で始まるか（サイズ欄の妥当性は問わない）。
pub fn starts_with_tag(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && &bytes[0..3] == b"ID3"
}

fn synchsafe(bytes: &[u8]) -> Option<usize> {
    let mut value = 0usize;
    for byte in bytes {
        if byte & 0x80 != 0 {
            return None;
        }
        value = (value << 7) | usize::from(*byte);
    }
    Some(value)
}

/// `ID3` で始まるタグを走査する。`bytes` はタグの先頭から（末尾はタグ内でよい）。
pub fn scan(bytes: &[u8]) -> Id3Scan {
    let mut scan = Id3Scan {
        records: Vec::new(),
        incomplete: None,
    };
    let Some(total_len) = tag_len(bytes) else {
        scan.mark(ScanIncompleteReason::StructureUnresolved);
        return scan;
    };
    let major = bytes[3];
    let flags = bytes[5];
    let declared_size = total_len.saturating_sub(HEADER_LEN);
    if declared_size > MAX_TAG_BYTES {
        scan.mark(ScanIncompleteReason::LimitReached);
        return scan;
    }
    let tag_end = HEADER_LEN.saturating_add(declared_size);
    if tag_end > bytes.len() {
        // タグがファイル末尾を超えている。読める範囲だけ読む。
        scan.mark(ScanIncompleteReason::StructureUnresolved);
    }
    let payload = &bytes[HEADER_LEN..tag_end.min(bytes.len())];

    // 2.2 のタグヘッダ圧縮フラグ（bit 6）は圧縮方式が未定義のため読まない。
    if major == 2 && flags & 0x40 != 0 {
        scan.mark(ScanIncompleteReason::StructureUnresolved);
        return scan;
    }

    // 2.2 / 2.3 の非同期化はタグ全体、2.4 はフレーム単位で戻す。
    let whole = flags & 0x80 != 0 && major < 4;
    let owned;
    let payload: &[u8] = if whole {
        owned = remove_unsynchronisation(payload);
        &owned
    } else {
        payload
    };

    let mut cursor = 0usize;
    if flags & 0x40 != 0 {
        // 拡張ヘッダ。2.3 は「サイズ4バイト＋宣言サイズ（サイズ欄を含まない）」、
        // 2.4 は「宣言サイズ（synchsafe。ヘッダ全体を含む）」。
        match major {
            3 => {
                let Some(size_bytes) = payload.get(0..4) else {
                    scan.mark(ScanIncompleteReason::StructureUnresolved);
                    return scan;
                };
                let size = u32::from_be_bytes(size_bytes.try_into().expect("4 bytes")) as usize;
                cursor = 4usize.saturating_add(size);
            }
            4 => {
                let Some(size) = payload.get(0..4).and_then(synchsafe) else {
                    scan.mark(ScanIncompleteReason::StructureUnresolved);
                    return scan;
                };
                cursor = size;
            }
            _ => {}
        }
        if cursor > payload.len() {
            scan.mark(ScanIncompleteReason::StructureUnresolved);
            return scan;
        }
    }

    let mut emitted = 0usize;
    while cursor < payload.len() {
        if emitted >= MAX_FRAMES {
            scan.mark(ScanIncompleteReason::LimitReached);
            return scan;
        }
        // パディング（全 0）はタグの終端。
        if payload[cursor] == 0 {
            break;
        }
        let Some(frame) = read_frame(payload, cursor, major) else {
            scan.mark(ScanIncompleteReason::StructureUnresolved);
            return scan;
        };
        cursor = frame.end;
        emitted += 1;
        scan.records
            .push(frame_record(&frame, major, flags & 0x80 != 0));
    }
    scan
}

impl Id3Scan {
    fn mark(&mut self, reason: ScanIncompleteReason) {
        if self.incomplete.is_none() {
            self.incomplete = Some(reason);
        }
    }
}

/// 0xFF 0x00 の詰め込みを 0xFF へ戻す。
fn remove_unsynchronisation(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        output.push(bytes[index]);
        if bytes[index] == 0xFF && bytes.get(index + 1) == Some(&0x00) {
            index += 2;
            continue;
        }
        index += 1;
    }
    output
}

struct Frame {
    id: [u8; 4],
    /// 格納されている本文（フレームヘッダの追加フィールドを含む）。
    data: Vec<u8>,
    format_flags: u8,
    end: usize,
}

fn read_frame(payload: &[u8], cursor: usize, major: u8) -> Option<Frame> {
    let (id_len, size_len) = if major == 2 { (3, 3) } else { (4, 4) };
    let id_bytes = payload.get(cursor..cursor.checked_add(id_len)?)?;
    if !id_bytes.iter().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let mut id = [b' '; 4];
    id[..id_len].copy_from_slice(id_bytes);
    let size_start = cursor.checked_add(id_len)?;
    let size_bytes = payload.get(size_start..size_start.checked_add(size_len)?)?;
    let size = if major == 2 {
        size_bytes
            .iter()
            .fold(0usize, |value, byte| (value << 8) | usize::from(*byte))
    } else if major == 3 {
        u32::from_be_bytes(size_bytes.try_into().ok()?) as usize
    } else {
        synchsafe(size_bytes)?
    };
    let format_flags = if major == 2 {
        0u8
    } else {
        let flags_start = size_start.checked_add(size_len)?;
        *payload.get(flags_start.checked_add(1)?)?
    };
    let data_start = size_start
        .checked_add(size_len)?
        .checked_add(if major == 2 { 0 } else { 2 })?;
    let data_end = data_start.checked_add(size)?;
    Some(Frame {
        id,
        data: payload.get(data_start..data_end)?.to_vec(),
        format_flags,
        end: data_end,
    })
}

/// 2.2 の3文字 ID を 2.3 以降の4文字 ID へ対応させる（仕様書 §6.4.4 の表）。
fn normalized_id(id: [u8; 4]) -> [u8; 4] {
    match &id {
        b"TT2 " => *b"TIT2",
        b"TP1 " => *b"TPE1",
        b"TP2 " => *b"TPE2",
        b"TAL " => *b"TALB",
        b"TCO " => *b"TCON",
        b"TCM " => *b"TCOM",
        b"TCR " => *b"TCOP",
        b"TYE " => *b"TDRC",
        b"TPB " => *b"TPUB",
        b"TSS " => *b"TSSE",
        b"TEN " => *b"TENC",
        b"COM " => *b"COMM",
        b"ULT " => *b"USLT",
        b"TXX " => *b"TXXX",
        b"WXX " => *b"WXXX",
        b"PIC " => *b"APIC",
        _ => id,
    }
}

/// フレーム ID を登録表の正規キーへ対応させる。
fn canonical_key(id: &[u8; 4]) -> Option<&'static str> {
    match id {
        b"TIT2" => Some("title"),
        b"TPE1" => Some("artist"),
        b"TPE2" => Some("album_artist"),
        b"TALB" => Some("album"),
        b"TCON" => Some("genre"),
        b"TCOM" => Some("composer"),
        b"TCOP" => Some("copyright"),
        b"TDRC" => Some("date"),
        b"TPUB" => Some("publisher"),
        b"TSSE" => Some("encoder"),
        b"TENC" => Some("encoded_by"),
        b"COMM" => Some("comment"),
        b"USLT" => Some("lyrics"),
        _ => None,
    }
}

fn frame_keyword(id: [u8; 4]) -> String {
    let end = id.iter().position(|byte| *byte == b' ').unwrap_or(4);
    String::from_utf8_lossy(&id[..end]).into_owned()
}

fn frame_record(frame: &Frame, major: u8, tag_unsynchronised: bool) -> RecordView<'static> {
    let id = normalized_id(frame.id);
    let mut tokens = DetailTokens::new();

    // 暗号化フレームは存在のみ（本文は復号できない）。
    let encrypted = match major {
        3 => frame.format_flags & 0x40 != 0,
        4 => frame.format_flags & 0x04 != 0,
        _ => false,
    };
    if encrypted {
        tokens.push_number("bytes", frame.data.len() as u64);
        return record_for("ID3v2 Frame", frame.id, String::new(), tokens);
    }
    let compressed = match major {
        3 => frame.format_flags & 0x80 != 0,
        4 => frame.format_flags & 0x08 != 0,
        _ => false,
    };
    // 追加フィールドの並びは版で異なる（§6.4.4）。
    let mut data = match major {
        3 => skip_v23_fields(&frame.data, frame.format_flags, &mut tokens),
        4 => skip_v24_fields(&frame.data, frame.format_flags, &mut tokens),
        _ => frame.data.clone(),
    };
    if compressed {
        // 圧縮フレームの解凍は後続の対応。存在とサイズだけ残す。
        tokens.push_number("bytes", data.len() as u64);
        tokens.push_token("compressed");
        return record_for("ID3v2 Frame", frame.id, String::new(), tokens);
    }
    if major == 4 && tag_unsynchronised {
        data = remove_unsynchronisation(&data);
    }

    let decoded = decode_body(id, &data, major);
    let mut all = DetailTokens::new();
    all.extend(tokens);
    if let Some(extra) = decoded.tokens {
        all.extend(extra);
    }
    let keyword = decoded
        .keyword
        .unwrap_or_else(|| frame_keyword(frame.id));
    record_for_owned(decoded.label, keyword, decoded.body, all)
}

/// 復号した1フレーム分。
struct Decoded {
    label: String,
    body: String,
    /// フレーム ID ではなくキー名を持つフレーム（TXXX / WXXX）のキー。
    keyword: Option<String>,
    tokens: Option<DetailTokens>,
}

fn decode_body(id: [u8; 4], data: &[u8], major: u8) -> Decoded {
    let plain = || Decoded {
        label: frame_label(id),
        body: String::new(),
        keyword: None,
        tokens: Some({
            let mut tokens = DetailTokens::new();
            tokens.push_number("bytes", data.len() as u64);
            tokens
        }),
    };
    let Some(&encoding) = data.first() else {
        return plain();
    };
    let rest = data.get(1..).unwrap_or_default();
    match &id {
        b"TXXX" => {
            let (description, value) = split_nul(rest, encoding);
            let description = decode_with(description, encoding);
            let value = decode_with(value, encoding);
            let label = av_keys::lookup(&description)
                .map_or_else(|| description.clone(), |entry| entry.label.to_owned());
            Decoded {
                label,
                body: value,
                keyword: Some(description),
                tokens: None,
            }
        }
        b"WXXX" => {
            let (description, url) = split_nul(rest, encoding);
            let description = decode_with(description, encoding);
            Decoded {
                label: if description.is_empty() {
                    "ID3v2 WXXX".to_owned()
                } else {
                    description.clone()
                },
                body: latin1(url),
                keyword: Some(description),
                tokens: None,
            }
        }
        b"COMM" | b"USLT" => {
            let language = rest.get(0..3).map(latin1).unwrap_or_default();
            let body_start = rest.get(3..).unwrap_or_default();
            let (description, value) = split_nul(body_start, encoding);
            let description = decode_with(description, encoding);
            let value = decode_with(value, encoding);
            let mut tokens = DetailTokens::new();
            if &language != "XXX" && !language.is_empty() {
                tokens.push_value("language", &language);
            }
            if !description.is_empty() {
                tokens.push_value("desc", &description);
            }
            Decoded {
                label: if &id == b"COMM" {
                    "Comment".to_owned()
                } else {
                    "Lyrics".to_owned()
                },
                body: value,
                keyword: None,
                tokens: Some(tokens),
            }
        }
        b"PRIV" => {
            let (owner, _) = split_nul(data, 0);
            let mut tokens = DetailTokens::new();
            tokens.push_value("owner", &latin1(owner));
            tokens.push_number("bytes", data.len() as u64);
            Decoded {
                label: "ID3v2 PRIV".to_owned(),
                body: String::new(),
                keyword: None,
                tokens: Some(tokens),
            }
        }
        b"APIC" => {
            let mut tokens = DetailTokens::new();
            tokens.push_number("bytes", data.len() as u64);
            Decoded {
                label: "ID3v2 APIC".to_owned(),
                body: String::new(),
                keyword: None,
                tokens: Some(tokens),
            }
        }
        _ if id[0] == b'T' => {
            // テキストフレーム。先頭のエンコーディングバイトで復号する。
            let mut body = decode_with(rest, encoding);
            if major == 4 {
                // 2.4 の複数値（NUL 区切り）は値ごとに別レコードにできないため、
                // 落とさずに改行で本文へ残す。
                body = body.replace('\0', "\n");
            } else {
                body = body.trim_end_matches('\0').to_owned();
            }
            Decoded {
                label: frame_label(id),
                body,
                keyword: None,
                tokens: None,
            }
        }
        _ if id[0] == b'W' => {
            // WXXX 以外の W 系は本文全体が Latin-1 の URL。
            Decoded {
                label: "ID3v2 URL".to_owned(),
                body: latin1(data),
                keyword: None,
                tokens: None,
            }
        }
        _ => plain(),
    }
}

fn frame_label(id: [u8; 4]) -> String {
    canonical_key(&id)
        .and_then(av_keys::lookup)
        .map_or_else(|| "ID3v2 Frame".to_owned(), |entry| entry.label.to_owned())
}

fn record_for(
    label: &str,
    id: [u8; 4],
    body: String,
    tokens: DetailTokens,
) -> RecordView<'static> {
    record_for_owned(label.to_owned(), frame_keyword(id), body, tokens)
}

fn record_for_owned(
    label: String,
    keyword: String,
    body: String,
    tokens: DetailTokens,
) -> RecordView<'static> {
    RecordView {
        source: Source::Id3,
        label: Cow::Owned(label),
        body: Cow::Owned(body),
        keyword: Some(Cow::Owned(keyword)),
        detail: tokens.finish(),
    }
}

/// 2.3 の追加フィールドを読み飛ばす（解凍後サイズ→暗号化方式→グループ ID）。
fn skip_v23_fields(data: &[u8], flags: u8, tokens: &mut DetailTokens) -> Vec<u8> {
    let mut cursor = 0usize;
    if flags & 0x80 != 0 {
        if let Some(size) = data.get(0..4) {
            let value = u32::from_be_bytes(size.try_into().expect("4 bytes")) as u64;
            tokens.push_number("uncompressed-bytes", value);
        }
        cursor += 4;
    }
    if flags & 0x40 != 0 {
        cursor += 1;
    }
    if flags & 0x20 != 0 {
        cursor += 1;
    }
    data.get(cursor..).map(<[u8]>::to_vec).unwrap_or_default()
}

/// 2.4 の追加フィールドを読み飛ばす（グループ ID→暗号化方式→ Data Length Indicator）。
fn skip_v24_fields(data: &[u8], flags: u8, tokens: &mut DetailTokens) -> Vec<u8> {
    let mut cursor = 0usize;
    if flags & 0x40 != 0 {
        cursor += 1;
    }
    if flags & 0x04 != 0 {
        cursor += 1;
    }
    if flags & 0x01 != 0 {
        if let Some(size) = data.get(cursor..cursor + 4).and_then(synchsafe) {
            tokens.push_number("uncompressed-bytes", size as u64);
        }
        cursor += 4;
    }
    data.get(cursor..).map(<[u8]>::to_vec).unwrap_or_default()
}

/// エンコーディング（0=Latin-1、1=UTF-16 BOM、2=UTF-16BE、3=UTF-8）で復号する。
fn decode_with(bytes: &[u8], encoding: u8) -> String {
    match encoding {
        1 => {
            if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
                utf16(rest, false)
            } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
                utf16(rest, true)
            } else {
                utf16(bytes, true)
            }
        }
        2 => utf16(bytes, true),
        3 => String::from_utf8_lossy(bytes).into_owned(),
        _ => latin1(bytes),
    }
}

fn utf16(bytes: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if big_endian {
                u16::from_be_bytes([pair[0], pair[1]])
            } else {
                u16::from_le_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    let mut output = String::with_capacity(units.len());
    for character in char::decode_utf16(units) {
        output.push(character.unwrap_or('\u{FFFD}'));
    }
    output
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

/// NUL（エンコーディング依存の 1 or 2 バイト）で分割する。
fn split_nul(data: &[u8], encoding: u8) -> (&[u8], &[u8]) {
    if encoding == 1 || encoding == 2 {
        let mut index = 0;
        while index + 1 < data.len() {
            if data[index] == 0 && data[index + 1] == 0 {
                return (&data[..index], &data[index + 2..]);
            }
            index += 2;
        }
        return (data, &[]);
    }
    match data.iter().position(|byte| *byte == 0) {
        Some(position) => (&data[..position], &data[position + 1..]),
        None => (data, &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::{scan, tag_len, Id3Scan};
    use crate::record::Source;

    fn synchsafe(value: usize) -> [u8; 4] {
        [
            ((value >> 21) & 0x7F) as u8,
            ((value >> 14) & 0x7F) as u8,
            ((value >> 7) & 0x7F) as u8,
            (value & 0x7F) as u8,
        ]
    }

    fn tag(major: u8, flags: u8, frames: &[u8]) -> Vec<u8> {
        let mut out = b"ID3".to_vec();
        out.push(major);
        out.push(0);
        out.push(flags);
        out.extend_from_slice(&synchsafe(frames.len()));
        out.extend_from_slice(frames);
        out
    }

    fn frame_v23(id: &[u8; 4], flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, flags]);
        out.extend_from_slice(payload);
        out
    }

    fn frame_v24(id: &[u8; 4], flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&synchsafe(payload.len()));
        out.extend_from_slice(&[0, flags]);
        out.extend_from_slice(payload);
        out
    }

    fn text(encoding: u8, value: &[u8]) -> Vec<u8> {
        let mut payload = vec![encoding];
        payload.extend_from_slice(value);
        payload
    }

    fn bodies(scan: &Id3Scan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    #[test]
    fn reads_text_frames_and_txxx_of_a_v23_tag() {
        let frames = [
            frame_v23(b"TIT2", 0, &text(3, b"a title")),
            frame_v23(b"TXXX", 0, &{
                let mut payload = vec![3u8];
                payload.extend_from_slice(b"prompt");
                payload.push(0);
                payload.extend_from_slice(b"a cat");
                payload
            }),
        ]
        .concat();
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(bodies(&scan), ["a title", "a cat"]);
        assert_eq!(scan.records[0].label, "Title");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("TIT2"));
        assert_eq!(scan.records[1].label, "prompt");
        assert_eq!(scan.records[1].keyword.as_deref(), Some("prompt"));
        assert!(scan.records.iter().all(|record| record.source == Source::Id3));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v24_uses_synchsafe_frame_sizes() {
        // 130 バイトの本文。通常バイナリで読むと 2 バイトずれる。
        let long = "あ".repeat(65);
        let frames = [
            frame_v24(b"TIT2", 0, &text(3, long.as_bytes())),
            frame_v24(b"TPE1", 0, &text(3, b"someone")),
        ]
        .concat();
        let scan = scan(&tag(4, 0, &frames));
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.records[0].body, long);
        assert_eq!(scan.records[1].body, "someone");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v23_uses_plain_frame_sizes() {
        let long = "b".repeat(300);
        let frames = [
            frame_v23(b"TIT2", 0, &text(0, long.as_bytes())),
            frame_v23(b"TPE1", 0, &text(0, b"someone")),
        ]
        .concat();
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.records[0].body, long);
        assert_eq!(scan.records[1].body, "someone");
    }

    #[test]
    fn reads_utf16_text_with_a_bom() {
        let mut payload = vec![1u8, 0xFF, 0xFE];
        for unit in "日本".encode_utf16() {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        let scan = scan(&tag(3, 0, &frame_v23(b"TIT2", 0, &payload)));
        assert_eq!(bodies(&scan), ["日本"]);
    }

    #[test]
    fn comment_frames_carry_language_and_description_in_detail() {
        let mut payload = vec![3u8];
        payload.extend_from_slice(b"eng");
        payload.extend_from_slice(b"a descriptor");
        payload.push(0);
        payload.extend_from_slice(b"the comment");
        let scan = scan(&tag(3, 0, &frame_v23(b"COMM", 0, &payload)));
        assert_eq!(bodies(&scan), ["the comment"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some("language=eng;desc=a descriptor")
        );
    }

    #[test]
    fn binary_frames_report_presence_and_length() {
        let scan = scan(&tag(3, 0, &frame_v23(b"APIC", 0, &[0u8; 30])));
        assert_eq!(bodies(&scan), [""]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("bytes=30"));
    }

    #[test]
    fn v22_frames_use_three_byte_ids_and_sizes() {
        let mut frame = b"TT2".to_vec();
        let payload = text(0, b"old title");
        frame.extend_from_slice(&[
            ((payload.len() >> 16) & 0xFF) as u8,
            ((payload.len() >> 8) & 0xFF) as u8,
            (payload.len() & 0xFF) as u8,
        ]);
        frame.extend_from_slice(&payload);
        let scan = scan(&tag(2, 0, &frame));
        assert_eq!(bodies(&scan), ["old title"]);
        assert_eq!(scan.records[0].keyword.as_deref(), Some("TT2"));
        assert_eq!(scan.records[0].label, "Title");
    }

    #[test]
    fn v22_compressed_tag_is_not_read() {
        let scan = scan(&tag(2, 0x40, &[]));
        assert!(scan.records.is_empty());
        assert!(scan.incomplete.is_some());
    }

    #[test]
    fn tag_len_rejects_a_broken_synchsafe_size() {
        assert_eq!(tag_len(b"ID3\x03\x00\x00\x00\x00\x00\x10"), Some(26));
        assert_eq!(tag_len(b"ID3\x03\x00\x00\x80\x00\x00\x00"), None);
        assert_eq!(tag_len(b"ID3"), None);
        assert_eq!(tag_len(b"OggS"), None);
    }

    #[test]
    fn padding_ends_the_frame_walk() {
        let mut frames = frame_v23(b"TIT2", 0, &text(3, b"a title"));
        frames.extend_from_slice(&[0u8; 20]);
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(bodies(&scan), ["a title"]);
        assert_eq!(scan.incomplete, None);
    }
}
