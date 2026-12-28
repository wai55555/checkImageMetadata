//! RIFF（WAV）と AIFF のメタデータ抽出（仕様書 §6.4.5 / §3.2）。
//!
//! WAV は `RIFF`／`RF64`／`BW64` ＋フォームタイプ `WAVE` を確認してチャンクを歩く。
//! チャンクはワードアライメントされるため、サイズが奇数のチャンクの後ろに
//! パディング1バイトがある。読むのは `LIST INFO` の各項目、`bext` の
//! Description と CodingHistory、`id3 `/`ID3 ` チャンク（[`crate::id3`] へ渡す）。
//! `data` チャンクはサイズで読み飛ばす。
//!
//! `RF64`／`BW64` は `ds64` チャンクを先に読み、全体サイズと `data` のサイズ、
//! およびサイズ欄が `0xFFFFFFFF` のチャンクの実サイズを ds64 から読み替える。
//!
//! AIFF は `FORM` ＋フォームタイプ `AIFF` のみを対象とし、読むのは `ID3 ` チャンク
//! だけとする（他のチャンクは読まない）。

use std::borrow::Cow;

use crate::av_keys;
use crate::extract::{Format, ScanIncompleteReason};
use crate::id3;
use crate::record::{DetailTokens, RecordView, Source};

/// メタデータブロック1個の上限（INFO リスト全体・bext）。§6.4.0。
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
const MAX_TAGS_PER_BLOCK: usize = 4096;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;
/// チャンクヘッダ辿りの歩数上限。§6.4.0。
const MAX_CHUNK_STEPS: usize = 1_000_000;

const RIFF_MAGICS: [&[u8; 4]; 3] = [b"RIFF", b"RF64", b"BW64"];
const FORM_MAGIC: &[u8; 4] = b"FORM";
const WAVE_FORM: &[u8; 4] = b"WAVE";
const BW64_FORM: &[u8; 4] = b"BW64";
const AIFF_FORM: &[u8; 4] = b"AIFF";
const UNKNOWN_SIZE: u32 = 0xFFFF_FFFF;
/// `bext` の固定部（CodingHistory より前）の長さ。
const BEXT_FIXED_LEN: usize = 602;

/// RIFF / AIFF の走査結果。
pub struct RiffScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// マジックバイトから WAV / AIFF を判定する。
///
/// `RIFF`／`RF64`／`BW64` はフォームタイプまで確認する（`BW64` のときだけ
/// `WAVE`／`BW64` のどちらでも受ける）。フォームタイプが `AVI ` のものは対象外。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    if bytes.len() < 12 {
        return None;
    }
    let magic: &[u8; 4] = bytes.get(0..4)?.try_into().ok()?;
    let form: &[u8; 4] = bytes.get(8..12)?.try_into().ok()?;
    if RIFF_MAGICS.contains(&magic) {
        let accepted = form == WAVE_FORM || (magic == b"BW64" && form == BW64_FORM);
        return accepted.then_some(Format::Wav);
    }
    if magic == FORM_MAGIC && form == AIFF_FORM {
        return Some(Format::Aiff);
    }
    None
}

/// WAV / AIFF を走査する。対象外なら None。
pub fn scan(bytes: &[u8]) -> Option<RiffScan> {
    match detect(bytes)? {
        Format::Wav => Some(scan_wav(bytes)),
        Format::Aiff => Some(scan_aiff(bytes)),
        _ => None,
    }
}

struct Walker {
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    steps: usize,
    /// 同一ファイル内の ID3 タグ（複数 `id3 ` チャンク等）で共有するレコード複製予算。
    id3_budget: crate::record::CloneBudget,
}

impl Walker {
    fn new() -> Self {
        Self {
            records: Vec::new(),
            incomplete: None,
            steps: 0,
            id3_budget: crate::record::CloneBudget::new(),
        }
    }

    fn mark(&mut self, reason: ScanIncompleteReason) {
        self.incomplete = crate::extract::merge_incomplete(self.incomplete, Some(reason));
    }

    /// 1歩進める。歩数上限に達したら false。
    fn tick(&mut self) -> bool {
        if self.steps >= MAX_CHUNK_STEPS {
            self.mark(ScanIncompleteReason::LimitReached);
            return false;
        }
        self.steps += 1;
        true
    }

    fn push(&mut self, record: RecordView<'static>) {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        self.records.push(record);
    }
}

/// ds64 チャンクの内容（RF64 / BW64）。
#[derive(Default)]
struct Ds64 {
    data_size: Option<u64>,
    /// チャンク ID＋64ビットサイズの列。
    table: Vec<([u8; 4], u64)>,
}

impl Ds64 {
    fn size_of(&self, id: &[u8; 4]) -> Option<usize> {
        self.table
            .iter()
            .find(|(known, _)| known == id)
            .and_then(|(_, size)| usize::try_from(*size).ok())
    }

    fn parse(payload: &[u8]) -> Option<Self> {
        // riffSize(8) + dataSize(8) + sampleCount(8) + tableLength(4)。
        let data_size = read_u64(payload, 8)?;
        let table_length = u32::from_le_bytes(payload.get(24..28)?.try_into().ok()?) as usize;
        let mut table = Vec::new();
        let mut cursor = 28usize;
        for _ in 0..table_length {
            let id: [u8; 4] = payload.get(cursor..cursor.checked_add(4)?)?.try_into().ok()?;
            let size = read_u64(payload, cursor.checked_add(4)?)?;
            table.push((id, size));
            cursor = cursor.checked_add(12)?;
        }
        Some(Self {
            data_size: Some(data_size),
            table,
        })
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn read_u32(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let array: [u8; 4] = slice.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(array)
    } else {
        u32::from_be_bytes(array)
    })
}

fn scan_wav(bytes: &[u8]) -> RiffScan {
    let mut walker = Walker::new();
    // `ds64` は本来ファイル先頭にあるが、後方に置かれたファイルでもサイズを読み替え
    // られるよう、ウォーク前に位置を探しておく。
    let mut ds64 = find_ds64(bytes).unwrap_or_default();
    let mut cursor = 12usize;
    // 上限は RIFF サイズではなく実ファイル長（画像版 D-25 と同じ）。
    while cursor < bytes.len() {
        if !walker.tick() {
            break;
        }
        let Some(id) = read_chunk_id(bytes, cursor) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        let Some(declared) = read_u32(bytes, cursor + 4, true) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        let payload_start = cursor + 8;
        let size = if declared == UNKNOWN_SIZE {
            // 32ビットのサイズ欄が 0xFFFFFFFF。ds64 のテーブル（data は dataSize）で
            // 読み替える。載っていない場合は巨大サイズとして打ち切る。
            let resolved = if &id == b"data" {
                ds64.data_size.and_then(|size| usize::try_from(size).ok())
            } else {
                ds64.size_of(&id)
            };
            match resolved {
                Some(size) => size,
                None => {
                    walker.mark(ScanIncompleteReason::StructureUnresolved);
                    break;
                }
            }
        } else {
            declared as usize
        };
        let Some(payload_end) = payload_start.checked_add(size) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        if payload_end > bytes.len() {
            if &id == b"data" {
                // 本体が実ファイル長を超える場合は末尾までとみなす（未完にしない）。
                break;
            }
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
        let payload = &bytes[payload_start..payload_end];
        match &id {
            b"ds64" => match Ds64::parse(payload) {
                Some(parsed) => ds64 = parsed,
                None => walker.mark(ScanIncompleteReason::StructureUnresolved),
            },
            b"LIST" => walker.handle_info(payload),
            b"bext" => walker.handle_bext(payload),
            b"id3 " | b"ID3 " => walker.handle_id3(payload),
            // data 等の対象外チャンクはサイズで読み飛ばす（未完にしない）。
            _ => {}
        }
        // チャンクはワードアライメントされる。
        let Some(next) = payload_end.checked_add(size % 2) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        if next <= cursor {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
        cursor = next;
    }
    RiffScan {
        format: Format::Wav,
        records: walker.records,
        incomplete: walker.incomplete,
    }
}

/// `ds64` チャンクを探して読む（RF64 / BW64）。ウォーク順に依存しない。
fn find_ds64(bytes: &[u8]) -> Option<Ds64> {
    const MAX_CANDIDATES: usize = 16;
    let mut from = 12usize;
    for _ in 0..MAX_CANDIDATES {
        let haystack = bytes.get(from..)?;
        let offset = memchr::memmem::find(haystack, b"ds64")?;
        let found = from + offset;
        // 見つけた位置はチャンク ID の先頭。直後の4バイトがサイズ欄。
        from = found + 4;
        let Some(size) = read_u32(bytes, found + 4, true) else {
            continue;
        };
        let payload_start = found + 8;
        let Some(payload) = (size as usize)
            .checked_add(payload_start)
            .and_then(|end| bytes.get(payload_start..end))
        else {
            continue;
        };
        if let Some(parsed) = Ds64::parse(payload) {
            return Some(parsed);
        }
    }
    None
}

/// AIFF。読むのは `ID3 ` チャンクだけ（チャンクサイズはビッグエンディアン）。
fn scan_aiff(bytes: &[u8]) -> RiffScan {
    let mut walker = Walker::new();
    let mut cursor = 12usize;
    while cursor < bytes.len() {
        if !walker.tick() {
            break;
        }
        let Some(id) = read_chunk_id(bytes, cursor) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        let Some(declared) = read_u32(bytes, cursor + 4, false) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        if declared == UNKNOWN_SIZE {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
        let size = declared as usize;
        let payload_start = cursor + 8;
        let Some(payload_end) = payload_start.checked_add(size) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        let Some(payload) = bytes.get(payload_start..payload_end) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        if &id == b"ID3 " {
            walker.handle_id3(payload);
        }
        let Some(next) = payload_end.checked_add(size % 2) else {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        };
        if next <= cursor {
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            break;
        }
        cursor = next;
    }
    RiffScan {
        format: Format::Aiff,
        records: walker.records,
        incomplete: walker.incomplete,
    }
}

fn read_chunk_id(bytes: &[u8], cursor: usize) -> Option<[u8; 4]> {
    bytes.get(cursor..cursor.checked_add(4)?)?.try_into().ok()
}

impl Walker {
    /// `LIST` チャンク。`INFO` リストの各項目をレコードにする。
    fn handle_info(&mut self, payload: &[u8]) {
        if payload.get(0..4) != Some(b"INFO") {
            // INFO 以外のリストは対象外。
            return;
        }
        if payload.len() > MAX_BLOCK_BYTES {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        // 末尾の全 0 パディングはタグではない。最終非 0 位置を 1 回だけ求めて
        // 走査範囲を線形に保つ（ループ毎の残り全体走査を避ける）。
        let content_end = payload
            .iter()
            .rposition(|byte| *byte != 0)
            .map_or(4, |index| (index + 1).max(4));
        let mut cursor = 4usize;
        let mut emitted = 0usize;
        while cursor < content_end {
            if !self.tick() {
                return;
            }
            let Some(id) = read_chunk_id(payload, cursor) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(size) = read_u32(payload, cursor + 4, true) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let size = size as usize;
            let start = cursor + 8;
            let Some(value) = payload.get(start..start.saturating_add(size)) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            // 追加が上限を超える時点で打ち切る（ちょうど 4096 件で追加が無ければ完了）。
            if emitted >= MAX_TAGS_PER_BLOCK {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            emitted += 1;
            self.push_info_record(&id, value);
            // サブチャンクもワードアライメントされる。
            cursor = start.saturating_add(size).saturating_add(size % 2);
        }
    }

    fn push_info_record(&mut self, id: &[u8; 4], value: &[u8]) {
        let fourcc = String::from_utf8_lossy(id).into_owned();
        let label = info_key(id)
            .and_then(av_keys::lookup)
            .map_or_else(|| fourcc.clone(), |entry| entry.label.to_owned());
        let mut tokens = DetailTokens::new();
        tokens.push_token("riff-info");
        self.push(RecordView {
            source: Source::RiffInfo,
            label: Cow::Owned(label),
            body: Cow::Owned(decode_text(value)),
            keyword: Some(Cow::Owned(fourcc)),
            detail: tokens.finish(),
        });
    }

    /// `bext` チャンク。テキストとして読むのは Description と CodingHistory のみで、
    /// 他のバイナリフィールドは本文にしない。
    fn handle_bext(&mut self, payload: &[u8]) {
        if payload.len() > MAX_BLOCK_BYTES {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        if payload.len() < BEXT_FIXED_LEN {
            // 固定部（602 バイト）が欠けている。読める範囲は返しつつ未完とする。
            self.mark(ScanIncompleteReason::StructureUnresolved);
        }
        if let Some(description) = payload.get(0..256) {
            let text = decode_text(description);
            if !text.is_empty() {
                self.push_bext_record("description", "Description", text);
            }
        }
        // CodingHistory は固定フィールド（602 バイト）以降の可変長テキスト。
        if let Some(history) = payload.get(BEXT_FIXED_LEN..) {
            let text = decode_text(history);
            if !text.is_empty() {
                self.push_bext_record("coding-history", "coding-history", text);
            }
        }
    }

    fn push_bext_record(&mut self, keyword: &str, label: &str, body: String) {
        let mut tokens = DetailTokens::new();
        tokens.push_token("riff-bext");
        self.push(RecordView {
            source: Source::RiffInfo,
            label: Cow::Owned(label.to_owned()),
            body: Cow::Owned(body),
            keyword: Some(Cow::Owned(keyword.to_owned())),
            detail: tokens.finish(),
        });
    }

    /// `id3 `/`ID3 ` チャンク。中身は ID3v2 パーサへ渡す。
    fn handle_id3(&mut self, payload: &[u8]) {
        let parsed = id3::scan_with_budget(payload, &mut self.id3_budget);
        for record in parsed.records {
            self.push(record);
        }
        if let Some(reason) = parsed.incomplete {
            self.mark(reason);
        }
    }
}

/// INFO の FourCC を登録表の正規キーへ対応させる。
fn info_key(id: &[u8; 4]) -> Option<&'static str> {
    match id {
        b"INAM" => Some("title"),
        b"IART" => Some("artist"),
        b"IPRD" => Some("album"),
        b"ICMT" => Some("comment"),
        b"ISFT" => Some("encoder"),
        b"ICRD" => Some("date"),
        b"IGNR" => Some("genre"),
        b"ICOP" => Some("copyright"),
        _ => None,
    }
}

/// テキストを復号する。UTF-8 を正とし、末尾の NUL パディングは落とす。
///
/// 壊れた箇所は落とさない。値に有効な UTF-8 の多バイト列が含まれる場合は、壊れた
/// バイトだけを置換文字にして残りを活かす（lossy）。ASCII と Latin-1 だけの値は
/// 従来どおり Latin-1 として読む。
fn decode_text(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    let bytes = &bytes[..end];
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) if has_multibyte_utf8(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Err(_) => bytes.iter().map(|byte| char::from(*byte)).collect(),
    }
}

/// 有効な UTF-8 の多バイト列を1つ以上含むか。
fn has_multibyte_utf8(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    while let Err(error) = std::str::from_utf8(rest) {
        let valid = error.valid_up_to();
        if rest.get(..valid).is_some_and(|head| head.iter().any(|byte| *byte >= 0x80)) {
            return true;
        }
        match error.error_len() {
            Some(skip) => match rest.get(valid + skip..) {
                Some(tail) => rest = tail,
                None => return false,
            },
            None => return false,
        }
    }
    bytes.len() != rest.len() && rest.iter().any(|byte| *byte >= 0x80)
}

#[cfg(test)]
mod tests {
    use super::{detect, scan, RiffScan, MAX_BLOCK_BYTES, MAX_CHUNK_STEPS};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::{RecordView, Source};

    // ---- 合成フィクスチャ ----

    fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    /// AIFF のチャンク（サイズはビッグエンディアン）。
    fn chunk_be(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn chunk_with_size(id: &[u8; 4], declared: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&declared.to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn riff(magic: &[u8; 4], form: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = form.to_vec();
        for chunk in chunks {
            body.extend_from_slice(chunk);
        }
        let mut out = magic.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn info_payload(entries: &[(&[u8; 4], &str)]) -> Vec<u8> {
        let mut payload = b"INFO".to_vec();
        for (id, value) in entries {
            payload.extend_from_slice(&chunk(id, value.as_bytes()));
        }
        payload
    }

    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        riff(b"RIFF", b"WAVE", chunks)
    }

    fn ds64_payload(data_size: u64, table: &[(&[u8; 4], u64)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u64.to_le_bytes()); // riffSize（未使用）
        payload.extend_from_slice(&data_size.to_le_bytes());
        payload.extend_from_slice(&0u64.to_le_bytes()); // sampleCount
        payload.extend_from_slice(&(table.len() as u32).to_le_bytes());
        for (id, size) in table {
            payload.extend_from_slice(*id);
            payload.extend_from_slice(&size.to_le_bytes());
        }
        payload
    }

    /// bext の固定長（602 バイト）を組み立てる。
    fn bext_payload(description: &str, originator: &str, coding_history: &str) -> Vec<u8> {
        let mut payload = vec![0u8; 602];
        payload[..description.len()].copy_from_slice(description.as_bytes());
        payload[256..256 + originator.len()].copy_from_slice(originator.as_bytes());
        payload.extend_from_slice(coding_history.as_bytes());
        payload
    }

    fn id3_tag(frames: &[u8]) -> Vec<u8> {
        let size = frames.len();
        let mut out = b"ID3\x03\x00\x00".to_vec();
        out.extend_from_slice(&[
            ((size >> 21) & 0x7F) as u8,
            ((size >> 14) & 0x7F) as u8,
            ((size >> 7) & 0x7F) as u8,
            (size & 0x7F) as u8,
        ]);
        out.extend_from_slice(frames);
        out
    }

    fn txxx(description: &str, value: &str) -> Vec<u8> {
        let mut payload = vec![3u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0);
        payload.extend_from_slice(value.as_bytes());
        let mut frame = b"TXXX".to_vec();
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&payload);
        frame
    }

    fn bodies(scan: &RiffScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn details(scan: &RiffScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.detail.as_deref())
            .collect()
    }

    fn keywords(scan: &RiffScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.keyword.as_deref())
            .collect()
    }

    fn labels(scan: &RiffScan) -> Vec<&str> {
        scan.records
            .iter()
            .map(|record: &RecordView<'static>| record.label.as_ref())
            .collect()
    }

    // ---- 形式判定 ----

    #[test]
    fn detect_reports_wav_and_aiff_and_rejects_other_riff_forms() {
        assert_eq!(detect(&wav(&[])), Some(Format::Wav));
        assert_eq!(detect(&riff(b"RF64", b"WAVE", &[])), Some(Format::Wav));
        assert_eq!(detect(&riff(b"BW64", b"WAVE", &[])), Some(Format::Wav));
        // BW64 のときだけフォームタイプ BW64 も受ける。
        assert_eq!(detect(&riff(b"BW64", b"BW64", &[])), Some(Format::Wav));
        assert_eq!(detect(&riff(b"RF64", b"BW64", &[])), None);

        // フォームタイプが AVI の RIFF は対象外（形式もレコードも返さない）。
        assert_eq!(detect(&riff(b"RIFF", b"AVI ", &[])), None);

        // AIFF は ID3 チャンクだけを読む対象。
        assert_eq!(detect(&riff(b"FORM", b"AIFF", &[])), Some(Format::Aiff));
        assert_eq!(detect(&riff(b"FORM", b"AIFC", &[])), None);

        assert_eq!(detect(b"RIFF"), None);
        assert_eq!(detect(b""), None);
    }

    #[test]
    fn avi_riff_scan_returns_nothing() {
        let file = riff(b"RIFF", b"AVI ", &[chunk(b"LIST", &info_payload(&[(b"INAM", "avi")]))]);
        assert!(scan(&file).is_none());
    }

    // ---- INFO ----

    #[test]
    fn reads_info_items_with_their_fourcc_keys() {
        let file = wav(&[
            chunk(
                b"LIST",
                &info_payload(&[
                    (b"INAM", "a title"),
                    (b"IART", "an artist"),
                    (b"IPRD", "an album"),
                    (b"ICMT", "a comment"),
                    (b"ISFT", "Lavf60.16.100"),
                ]),
            ),
            chunk(b"data", &[0u8; 16]),
        ]);
        let scan = scan(&file).expect("riff");
        assert_eq!(scan.format, Format::Wav);
        assert_eq!(
            bodies(&scan),
            ["a title", "an artist", "an album", "a comment", "Lavf60.16.100"]
        );
        assert_eq!(
            keywords(&scan),
            [
                Some("INAM"),
                Some("IART"),
                Some("IPRD"),
                Some("ICMT"),
                Some("ISFT")
            ]
        );
        assert_eq!(
            labels(&scan),
            ["Title", "Artist", "Album", "Comment", "Encoder"]
        );
        assert!(scan
            .records
            .iter()
            .all(|record| record.source == Source::RiffInfo));
        assert_eq!(
            details(&scan),
            [
                Some("riff-info"),
                Some("riff-info"),
                Some("riff-info"),
                Some("riff-info"),
                Some("riff-info")
            ]
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn odd_sized_chunks_are_padded_to_word_boundaries() {
        // LIST のサイズが奇数（INFO + 奇数長の値 + パディング）。
        let mut payload = b"INFO".to_vec();
        payload.extend_from_slice(&chunk(b"INAM", b"odd"));
        payload.extend_from_slice(&chunk(b"IART", b"after odd"));
        let file = wav(&[
            chunk(b"LIST", &payload),
            chunk(b"ISFT", b"odd top level"),
            chunk(b"LIST", &info_payload(&[(b"ICMT", "after odd chunk")])),
        ]);
        let scan = scan(&file).expect("riff");
        assert_eq!(
            bodies(&scan),
            ["odd", "after odd", "after odd chunk"]
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn unregistered_info_items_keep_their_fourcc_as_label() {
        let file = wav(&[chunk(b"LIST", &info_payload(&[(b"IENG", "an engineer")]))]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["an engineer"]);
        assert_eq!(scan.records[0].label, "IENG");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("IENG"));
    }

    #[test]
    fn non_info_lists_are_ignored() {
        let mut payload = b"adtl".to_vec();
        payload.extend_from_slice(&chunk(b"labl", b"not info"));
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    // ---- bext ----

    #[test]
    fn reads_only_the_text_fields_of_bext() {
        let file = wav(&[chunk(
            b"bext",
            &bext_payload("a description", "an originator", "A=PCM,F=48000,W=16,M=stereo"),
        )]);
        let scan = scan(&file).expect("riff");
        assert_eq!(
            bodies(&scan),
            ["a description", "A=PCM,F=48000,W=16,M=stereo"]
        );
        assert_eq!(keywords(&scan), [Some("description"), Some("coding-history")]);
        assert_eq!(details(&scan), [Some("riff-bext"), Some("riff-bext")]);
        // Originator 等のバイナリ／固定フィールドは本文にしない。
        assert!(!bodies(&scan).contains(&"an originator"));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn short_bext_is_reported_incomplete() {
        // 固定部（602 バイト）に満たない bext。読める範囲は返しつつ未完とする。
        let file = wav(&[chunk(b"bext", &[0u8; 100])]);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- id3 チャンク ----

    #[test]
    fn reads_id3_chunks_through_the_shared_parser() {
        let file = wav(&[
            chunk(b"data", &[0u8; 8]),
            chunk(b"id3 ", &id3_tag(&txxx("prompt", "a wav prompt"))),
        ]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["a wav prompt"]);
        assert_eq!(scan.records[0].source, Source::Id3);
        assert_eq!(scan.records[0].label, "prompt");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("prompt"));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn uppercase_id3_chunk_ids_are_also_accepted() {
        let file = wav(&[chunk(b"ID3 ", &id3_tag(&txxx("workflow", "{}")))]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["{}"]);
        assert_eq!(scan.records[0].source, Source::Id3);
    }

    #[test]
    fn a_broken_id3_chunk_is_reported_incomplete() {
        let mut broken = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
        broken.extend_from_slice(&[0u8; 8]);
        let file = wav(&[chunk(b"id3 ", &broken)]);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- RF64 / ds64 ----

    #[test]
    fn rf64_resolves_the_data_size_and_keeps_walking() {
        // data のサイズ欄は 0xFFFFFFFF、実サイズは ds64 の dataSize。
        let data = vec![0u8; 32];
        let files = riff(
            b"RF64",
            b"WAVE",
            &[
                chunk(b"ds64", &ds64_payload(data.len() as u64, &[])),
                chunk_with_size(b"data", 0xFFFF_FFFF, &data),
                chunk(b"LIST", &info_payload(&[(b"INAM", "after data")])),
            ],
        );
        let scan = scan(&files).expect("riff");
        assert_eq!(bodies(&scan), ["after data"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn rf64_resolves_other_chunks_from_the_ds64_table() {
        let payload = info_payload(&[(b"INAM", "table resolved")]);
        let file = riff(
            b"RF64",
            b"WAVE",
            &[
                chunk(b"ds64", &ds64_payload(0, &[(b"LIST", payload.len() as u64)])),
                chunk_with_size(b"LIST", 0xFFFF_FFFF, &payload),
            ],
        );
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["table resolved"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn unknown_size_chunk_outside_the_ds64_table_is_reported_incomplete() {
        let payload = info_payload(&[(b"INAM", "unreachable")]);
        let file = riff(
            b"RF64",
            b"WAVE",
            &[
                chunk(b"ds64", &ds64_payload(0, &[])),
                chunk_with_size(b"LIST", 0xFFFF_FFFF, &payload),
            ],
        );
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_data_chunk_larger_than_the_file_ends_the_walk_without_incomplete() {
        let mut file = riff(b"RIFF", b"WAVE", &[chunk(b"LIST", &info_payload(&[(b"INAM", "a title")]))]);
        file.extend_from_slice(b"data");
        file.extend_from_slice(&0xFFFF_FF00u32.to_le_bytes());
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["a title"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn ds64_placed_after_an_unknown_size_chunk_is_still_used() {
        // ds64 が LIST の後ろにある RF64。LIST のサイズ欄は 0xFFFFFFFF。
        let list_payload = info_payload(&[(b"INAM", "after ds64")]);
        let ds64 = chunk(
            b"ds64",
            &ds64_payload(0, &[(b"LIST", list_payload.len() as u64)]),
        );
        let file = riff(
            b"RF64",
            b"WAVE",
            &[chunk_with_size(b"LIST", 0xFFFF_FFFF, &list_payload), ds64],
        );
        assert!(super::find_ds64(&file).is_some(), "ds64 not found");
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["after ds64"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn info_values_with_one_broken_byte_keep_their_valid_text() {
        // 有効な UTF-8（日本語）の途中に 1 バイトの不正バイトを挟む。
        let mut value = "日本語".as_bytes().to_vec();
        value.push(0x80); // 単独では不正な UTF-8
        value.extend_from_slice("タイトル".as_bytes());
        let file = wav(&[chunk(b"LIST", &{
            let mut payload = b"INFO".to_vec();
            payload.extend_from_slice(&chunk(b"INAM", &value));
            payload
        })]);
        let scan = scan(&file).expect("riff");
        let body = bodies(&scan)[0];
        assert!(body.starts_with("日本語"), "{body}");
        assert!(body.ends_with("タイトル"), "{body}");
        assert!(body.contains('\u{FFFD}'), "{body}");
    }

    // ---- 上限 ----

    #[test]
    fn info_tag_count_limit_is_reported_incomplete() {
        let entries: Vec<(Vec<u8>, String)> = (0..4097)
            .map(|index| {
                (
                    format!("I{:03}", index % 1000).into_bytes(),
                    format!("v{index}"),
                )
            })
            .collect();
        let mut payload = b"INFO".to_vec();
        for (id, value) in &entries {
            let id: [u8; 4] = [id[0], id[1], id[2], id[3]];
            payload.extend_from_slice(&chunk(&id, value.as_bytes()));
        }
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn id3_chunks_share_the_clone_budget_across_chunks() {
        let description = "d".repeat(4 * 1024 * 1024);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0x00);
        for index in 0..3 {
            if index > 0 {
                payload.push(0x00);
            }
            payload.extend_from_slice(format!("v{index}").as_bytes());
        }
        let mut frame = b"TXXX".to_vec();
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&payload);
        let tag = id3_tag(&frame);
        let chunks: Vec<Vec<u8>> = (0..3).map(|_| chunk(b"id3 ", &tag)).collect();
        let scan = scan(&wav(&chunks)).expect("riff");
        // 1 レコード 8 MiB、合計 64 MiB の予算を 3 チャンクで共有するため 8 件で打ち切り。
        assert_eq!(scan.records.len(), 8);
        assert_eq!(
            bodies(&scan),
            ["v0", "v1", "v2", "v0", "v1", "v2", "v0", "v1"]
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn mark_priority_prefers_structure_then_limit() {
        let mut walker = super::Walker::new();
        walker.mark(ScanIncompleteReason::LimitReached);
        walker.mark(ScanIncompleteReason::StructureUnresolved);
        assert_eq!(
            walker.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        let mut walker = super::Walker::new();
        walker.mark(ScanIncompleteReason::FallbackNotFound);
        walker.mark(ScanIncompleteReason::LimitReached);
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn huge_zero_region_with_trailing_nonzero_is_linear_and_capped() {
        // 64 MiB の全ゼロ列＋末尾に非 0 バイト。末尾ゼロ判定が線形であることと、
        // ゼロ chunk がレコード上限 4096 件で打ち切られることを固定する。
        let mut payload = b"INFO".to_vec();
        payload.resize(MAX_BLOCK_BYTES, 0);
        payload[MAX_BLOCK_BYTES - 1] = 1;
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn info_tag_count_exactly_with_trailing_padding_completes() {
        let mut payload = b"INFO".to_vec();
        for _ in 0..4096 {
            payload.extend_from_slice(&chunk(b"I000", b"v"));
        }
        payload.extend_from_slice(&[0u8; 2]);
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn total_record_limit_exactly_completes() {
        let mut chunks = Vec::new();
        for block in 0..4 {
            let mut payload = b"INFO".to_vec();
            for index in 0..4096 {
                let value = format!("v{}", block * 4096 + index);
                payload.extend_from_slice(&chunk(b"I000", value.as_bytes()));
            }
            chunks.push(chunk(b"LIST", &payload));
        }
        let scan = scan(&wav(&chunks)).expect("riff");
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(scan.incomplete, None);
        let values = bodies(&scan);
        for (index, expected) in [
            (0, "v0"),
            (4095, "v4095"),
            (4096, "v4096"),
            (8191, "v8191"),
            (8192, "v8192"),
            (12287, "v12287"),
            (12288, "v12288"),
            (16383, "v16383"),
        ] {
            assert_eq!(values[index], expected, "value at {index}");
        }
    }

    #[test]
    fn info_block_larger_than_the_limit_is_skipped_as_incomplete() {
        let mut payload = b"INFO".to_vec();
        payload.resize(MAX_BLOCK_BYTES + 1, 0);
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    // ---- AIFF ----

    #[test]
    fn aiff_reads_only_the_id3_chunk() {
        let mut file = b"FORM".to_vec();
        let mut body = b"AIFF".to_vec();
        body.extend_from_slice(&chunk_be(b"NAME", b"aiff name"));
        body.extend_from_slice(&chunk_be(b"AUTH", b"aiff author"));
        body.extend_from_slice(&chunk_be(b"ID3 ", &id3_tag(&txxx("prompt", "an aiff prompt"))));
        body.extend_from_slice(&chunk_be(b"SSND", &[0u8; 8]));
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend_from_slice(&body);

        let scan = scan(&file).expect("riff");
        assert_eq!(scan.format, Format::Aiff);
        assert_eq!(bodies(&scan), ["an aiff prompt"]);
        assert_eq!(scan.records[0].source, Source::Id3);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn aiff_without_an_id3_chunk_yields_nothing() {
        let mut file = b"FORM".to_vec();
        let mut body = b"AIFF".to_vec();
        body.extend_from_slice(&chunk_be(b"NAME", b"aiff name"));
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend_from_slice(&body);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    // ---- 負例 ----

    #[test]
    fn an_ordinary_music_wav_does_not_gain_generation_keys() {
        let file = wav(&[
            chunk(b"fmt ", &[0u8; 16]),
            chunk(
                b"LIST",
                &info_payload(&[(b"INAM", "a song"), (b"ISFT", "Lavf60.16.100")]),
            ),
            chunk(b"data", &[0u8; 64]),
        ]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["a song", "Lavf60.16.100"]);
        assert_eq!(keywords(&scan), [Some("INAM"), Some("ISFT")]);
        assert!(
            !scan
                .records
                .iter()
                .any(|record| matches!(record.keyword.as_deref(), Some("prompt") | Some("workflow"))),
            "records: {:?}",
            bodies(&scan)
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn media_payload_text_is_never_turned_into_records() {
        // data の中に INFO 様のバイト列を入れても読まない。
        let mut payload = b"INFO".to_vec();
        payload.extend_from_slice(&chunk(b"INAM", b"inside the audio"));
        let file = wav(&[chunk(b"data", &payload)]);
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn a_chunk_walk_that_reaches_the_step_limit_stops_as_incomplete() {
        // サイズ 0 の JUNK チャンクを歩数上限より多く並べる。
        let chunks = MAX_CHUNK_STEPS + 1;
        let mut file = riff(b"RIFF", b"WAVE", &[]);
        file.reserve(chunks * 8);
        for _ in 0..chunks {
            file.extend_from_slice(b"JUNK");
            file.extend_from_slice(&0u32.to_le_bytes());
        }
        let scan = scan(&file).expect("riff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn bext_chunk_at_the_block_limit_is_read() {
        // bext ペイロードがブロック上限ちょうどでも読める（判定は「超えたら」）。
        let mut payload = vec![0u8; MAX_BLOCK_BYTES];
        payload[..5].copy_from_slice(b"hello");
        let file = wav(&[chunk(b"bext", &payload)]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["hello"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn bext_chunk_over_the_block_limit_is_skipped_as_incomplete() {
        let oversized = vec![0u8; MAX_BLOCK_BYTES + 1];
        let file = wav(&[
            chunk(b"bext", &oversized),
            chunk(b"LIST", &info_payload(&[(b"INAM", "kept")])),
        ]);
        let scan = scan(&file).expect("riff");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn record_total_limit_is_reported_incomplete() {
        // 1 リスト 4096 件の LIST INFO を 5 つ並べ、ファイル全体の上限 16384 件で打ち切る。
        let mut chunks = Vec::new();
        for block in 0..5 {
            let mut payload = b"INFO".to_vec();
            for index in 0..4096 {
                let value = format!("v{}", block * 4096 + index);
                payload.extend_from_slice(&chunk(b"I000", value.as_bytes()));
            }
            chunks.push(chunk(b"LIST", &payload));
        }
        let scan = scan(&wav(&chunks)).expect("riff");
        assert_eq!(scan.records.len(), 16384);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        let values = bodies(&scan);
        for (index, expected) in [
            (0, "v0"),
            (4095, "v4095"),
            (4096, "v4096"),
            (8191, "v8191"),
            (8192, "v8192"),
            (12287, "v12287"),
            (12288, "v12288"),
            (16383, "v16383"),
        ] {
            assert_eq!(values[index], expected, "value at {index}");
        }
    }

    #[test]
    fn info_exact_with_trailing_nonzero_fragment_is_structure_unresolved() {
        let mut payload = b"INFO".to_vec();
        for _ in 0..4096 {
            payload.extend_from_slice(&chunk(b"I000", b"v"));
        }
        payload.extend_from_slice(&[1, 2, 3]);
        let file = wav(&[chunk(b"LIST", &payload)]);
        let scan = scan(&file).expect("riff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn truncated_inputs_never_panic() {
        let file = wav(&[
            chunk(b"LIST", &info_payload(&[(b"INAM", "a title"), (b"IART", "an artist")])),
            chunk(b"bext", &bext_payload("a description", "originator", "history")),
            chunk(b"id3 ", &id3_tag(&txxx("prompt", "a prompt"))),
            chunk(b"data", &[0u8; 16]),
        ]);
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
            let _ = detect(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let _ = scan(&garbage);
        let mut with_magic = wav(&[]);
        with_magic.extend_from_slice(&garbage);
        let _ = scan(&with_magic);
    }
}
