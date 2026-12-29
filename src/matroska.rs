//! Matroska / WebM（EBML）の要素ウォークとメタデータ抽出（仕様書 §6.4.2）。
//!
//! 主経路は EBML ヘッダを確認して Segment の子を歩き、`SeekHead` があれば `Tags` の
//! 位置へ直接ジャンプする（`SeekPosition` は Segment のデータ先頭からの相対位置）。
//! `Cluster` はサイズで読み飛ばし、本体には触れない。
//!
//! unknown-size は3段階で扱う。(1) 構造的終端（その階層の子として無効で祖先階層で
//! 有効な要素 ID が現れた時点で終端）、(2) それでも Segment の終端へ到達できない場合、
//! (3) `Tags` 要素 ID のバイト走査フォールバック。フォールバックで得たレコードには
//! [`record::AV_FALLBACK_UNPROVEN`] を付け、未完として返す。

use std::borrow::Cow;

use crate::av_keys;
use crate::extract::{Format, ScanIncompleteReason};
use crate::record::{self, sanitized_len_and_changed, CloneBudget, DetailTokens, RecordView, Source};

/// メタデータブロック1個の上限（`Tags` 要素全体）。§6.4.0。
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
const MAX_TAGS_PER_BLOCK: usize = 4096;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;
/// 入れ子の深さ上限。§6.4.0。
const MAX_DEPTH: usize = 16;
/// 要素ヘッダ辿りの歩数上限。§6.4.0。
const MAX_ELEMENT_STEPS: usize = 1_000_000;
/// フォールバックの候補試行上限。§6.4.0。
const MAX_FALLBACK_CANDIDATES: usize = 16;

const ID_EBML: u64 = 0x1A45_DFA3;
const ID_DOCTYPE: u64 = 0x4282;
const ID_SEGMENT: u64 = 0x1853_8067;
const ID_SEEK_HEAD: u64 = 0x114D_9B74;
const ID_SEEK: u64 = 0x4DBB;
const ID_SEEK_ID: u64 = 0x53AB;
const ID_SEEK_POSITION: u64 = 0x53AC;
const ID_INFO: u64 = 0x1549_A966;
const ID_TITLE: u64 = 0x7BA9;
const ID_MUXING_APP: u64 = 0x4D80;
const ID_WRITING_APP: u64 = 0x5741;
const ID_TAGS: u64 = 0x1254_C367;
const ID_TAG: u64 = 0x7373;
const ID_TARGETS: u64 = 0x63C0;
const ID_TARGET_TYPE_VALUE: u64 = 0x68CA;
const ID_TARGET_TYPE: u64 = 0x63CA;
const ID_SIMPLE_TAG: u64 = 0x67C8;
const ID_TAG_NAME: u64 = 0x45A3;
const ID_TAG_STRING: u64 = 0x4487;
const ID_TAG_BINARY: u64 = 0x4485;
const ID_TAG_LANGUAGE: u64 = 0x447A;
const ID_CLUSTER: u64 = 0x1F43_B675;
const ID_VOID: u64 = 0xEC;
const ID_CRC32: u64 = 0xBF;

/// `Tags` 要素 ID のバイト列（バイト走査フォールバック用）。
const TAGS_ID_BYTES: [u8; 4] = [0x12, 0x54, 0xC3, 0x67];

/// Segment の子として有効な要素 ID。
const SEGMENT_CHILD_IDS: [u64; 9] = [
    ID_SEEK_HEAD,
    ID_INFO,
    ID_CLUSTER,
    0x1654_AE6B, // Tracks
    0x1C53_BB6B, // Cues
    0x1043_A770, // Chapters
    0x1941_A469, // Attachments
    ID_TAGS,
    ID_SEGMENT,
];

/// `Info` の子として有効な要素 ID（構造的終端の判定用）。
const INFO_CHILD_IDS: [u64; 7] = [
    0x002A_D7B1, // TimestampScale
    0x4489,    // Duration
    0x4461,    // DateUTC
    0x73A4,    // SegmentUID
    ID_TITLE,
    ID_MUXING_APP,
    ID_WRITING_APP,
];

/// `SeekHead` の子として有効な要素 ID。
const SEEK_HEAD_CHILD_IDS: [u64; 1] = [ID_SEEK];

/// `Tags` の子として有効な要素 ID。
const TAGS_CHILD_IDS: [u64; 1] = [ID_TAG];

/// `Tracks` の子として有効な要素 ID。
const TRACKS_CHILD_IDS: [u64; 1] = [0xAE];

/// unknown-size 要素の子として有効な要素 ID の集合。
fn unknown_size_children(id: u64) -> &'static [u64] {
    match id {
        ID_CLUSTER => &CLUSTER_CHILD_IDS,
        ID_INFO => &INFO_CHILD_IDS,
        ID_SEEK_HEAD => &SEEK_HEAD_CHILD_IDS,
        ID_TAGS => &TAGS_CHILD_IDS,
        0x1654_AE6B => &TRACKS_CHILD_IDS, // Tracks
        // 子の集合が不明な要素は、Segment の子が現れた時点で終端とみなす。
        _ => &[],
    }
}

/// Cluster の子として有効な要素 ID（構造的終端の判定用）。
const CLUSTER_CHILD_IDS: [u64; 6] = [
    0xE7, // Timecode
    0x5854, // SilentTracks
    0xA7, // Position
    0xAB, // PrevSize
    0xA3, // SimpleBlock
    0xA0, // BlockGroup
];

/// Matroska の走査結果。
pub struct MatroskaScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// マジックバイトから EBML かどうかを判定し、DocType で `format` を決める。
///
/// DocType が `webm` なら [`Format::Webm`]、それ以外（`matroska` 等）は
/// [`Format::Mkv`]。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    if bytes.len() < 4 || bytes[0..4] != [0x1A, 0x45, 0xDF, 0xA3] {
        return None;
    }
    let mut doctype = None;
    if let Some(header) = read_element(bytes, 0, bytes.len()) {
        if header.id == ID_EBML {
            let payload_start = header.header_len;
            let header_payload_end = match payload_end(header.header_len, header.size, bytes.len()) {
                Some(end) => end,
                None => bytes.len(),
            };
            let mut cursor = payload_start;
            let mut steps = 0usize;
            while cursor < header_payload_end {
                // EBML ヘッダの子走査も歩数上限で打ち切る（打ち切り時はそれまでに
                // 見つかった DocType を採用し、無ければ Mkv とする）。
                if steps >= MAX_ELEMENT_STEPS {
                    break;
                }
                steps += 1;
                let Some(child) = read_element(bytes, cursor, header_payload_end) else {
                    break;
                };
                let Some(child_end) = payload_end(
                    cursor + child.header_len,
                    child.size,
                    header_payload_end,
                ) else {
                    break;
                };
                if child.id == ID_DOCTYPE {
                    let text = &bytes[cursor + child.header_len..child_end];
                    doctype = Some(
                        String::from_utf8_lossy(text)
                            .trim_end_matches('\0')
                            .to_ascii_lowercase(),
                    );
                }
                if child_end <= cursor {
                    break;
                }
                cursor = child_end;
            }
        }
    }
    Some(match doctype.as_deref() {
        Some("webm") => Format::Webm,
        _ => Format::Mkv,
    })
}

/// Matroska / WebM を走査する。EBML でなければ None。
pub fn scan(bytes: &[u8]) -> Option<MatroskaScan> {
    let format = detect(bytes)?;
    let mut walker = Walker::new(bytes);
    let mut cursor = 0usize;
    let mut reached_segment = false;
    while cursor < bytes.len() {
        if !walker.tick() {
            break;
        }
        let Some(element) = read_element(bytes, cursor, bytes.len()) else {
            break;
        };
        if element.id == ID_SEGMENT {
            reached_segment = true;
            let data_start = cursor + element.header_len;
            let data_end = match element.size {
                Some(size) => match usize::try_from(size)
                    .ok()
                    .and_then(|size| data_start.checked_add(size))
                {
                    Some(end) if end <= bytes.len() => end,
                    // Segment の宣言サイズが実ファイル長を超える（切り詰め）。
                    // 欠けた末尾に後続要素があったか判定できないため未完とする。
                    _ => {
                        walker.mark(ScanIncompleteReason::StructureUnresolved);
                        bytes.len()
                    }
                },
                // Segment が unknown-size の場合はファイル末尾まで。
                None => bytes.len(),
            };
            walker.segment_data_start = data_start;
            walker.segment_data_end = data_end;
            let saved_unproven = walker.unproven;
            walker.walk_segment(data_start, data_end);
            // 復旧印は Segment の外へ持ち越さない。
            walker.unproven = saved_unproven;
            cursor = data_end;
        } else {
            let Some(end) = payload_end(cursor + element.header_len, element.size, bytes.len()) else {
                break;
            };
            cursor = end;
        }
    }
    if !reached_segment {
        // Segment に到達しないまま走査が壊れた。対象メタデータを読めていない。
        walker.mark(ScanIncompleteReason::StructureUnresolved);
    }
    Some(MatroskaScan {
        format,
        records: walker.records,
        incomplete: walker.incomplete,
    })
}

/// EBML 可変長整数（要素ヘッダ）を読む。
///
/// `keep_marker` が true なら要素 ID としてマーカービットを残し、false なら
/// サイズとしてマーカービットを落とす。
fn read_vint(bytes: &[u8], offset: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *bytes.get(offset)?;
    if first == 0 {
        return None;
    }
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || offset.checked_add(length)? > bytes.len() {
        return None;
    }
    let value_bits = (1u64 << (8 - length)) - 1;
    let mut value = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first) & value_bits
    };
    for index in 1..length {
        value = (value << 8) | u64::from(bytes[offset + index]);
    }
    Some((value, length))
}

#[derive(Clone, Copy, Debug)]
struct Element {
    id: u64,
    header_len: usize,
    /// None は unknown-size。
    size: Option<u64>,
}

fn read_element(bytes: &[u8], offset: usize, parent_end: usize) -> Option<Element> {
    let (id, id_len) = read_vint(bytes, offset, true)?;
    if id_len > 4 || offset.checked_add(id_len)? >= parent_end {
        return None;
    }
    let (size_value, size_len) = read_vint(bytes, offset + id_len, false)?;
    let header_len = id_len + size_len;
    if offset.checked_add(header_len)? > parent_end {
        return None;
    }
    // 値ビットが全て 1 なら unknown-size。
    let max_value = (1u64 << (7 * size_len)) - 1;
    let size = if size_value == max_value {
        None
    } else {
        Some(size_value)
    };
    Some(Element {
        id,
        header_len,
        size,
    })
}

/// ペイロード先頭とサイズから要素の終端位置を返す。unknown-size や範囲外は None。
fn payload_end(start: usize, size: Option<u64>, parent_end: usize) -> Option<usize> {
    let size = usize::try_from(size?).ok()?;
    let end = start.checked_add(size)?;
    (end <= parent_end).then_some(end)
}

struct Walker<'a> {
    bytes: &'a [u8],
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    steps: usize,
    /// 復旧・フォールバック経路を通ったか（以後のレコードに印を付ける）。
    unproven: bool,
    /// 構造解析で確定した要素の範囲（start 昇順・非重複の区間マップ）。
    covered: std::collections::BTreeMap<usize, usize>,
    /// Segment のデータ終端（SeekHead のジャンプ先をこの範囲に限る）。
    segment_data_end: usize,
    /// 解析済み `Tags` 要素の開始位置（SeekHead ジャンプとの二重読み防止）。
    parsed_tags: std::collections::HashSet<usize>,
    segment_data_start: usize,
    /// 同一ファイル内の全 `Tags` 要素で共有するレコード複製予算。
    clone_budget: CloneBudget,
}

impl<'a> Walker<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            records: Vec::new(),
            incomplete: None,
            steps: 0,
            unproven: false,
            covered: std::collections::BTreeMap::new(),
            parsed_tags: std::collections::HashSet::new(),
            segment_data_start: 0,
            segment_data_end: 0,
            clone_budget: CloneBudget::new(),
        }
    }

    fn tick(&mut self) -> bool {
        if self.steps >= MAX_ELEMENT_STEPS {
            self.mark(ScanIncompleteReason::LimitReached);
            return false;
        }
        self.steps += 1;
        true
    }

    fn mark(&mut self, reason: ScanIncompleteReason) {
        self.incomplete = crate::extract::merge_incomplete(self.incomplete, Some(reason));
    }

    /// 確定済み範囲を start 昇順・非重複（隣接は結合）の BTreeMap で保持し、
    /// 挿入・結合・重なり判定を償却 O(log n) で行う（Vec のような尾部一括シフトは
    /// 起きないが、ノード分割・再平衡の償却コストはある）。
    fn cover(&mut self, start: usize, end: usize) {
        if end <= start {
            return;
        }
        let mut new_start = start;
        let mut new_end = end;
        // 直前の区間が接する／重なる場合は取り込む。
        if let Some((&covered_start, &covered_end)) = self.covered.range(..start).next_back() {
            if covered_end >= start {
                new_start = covered_start;
                new_end = new_end.max(covered_end);
                self.covered.remove(&covered_start);
            }
        }
        // 新区間の範囲に始まる区間を順に取り込む（new_end は単調増加）。
        while let Some((&covered_start, &covered_end)) =
            self.covered.range(new_start..=new_end).next()
        {
            self.covered.remove(&covered_start);
            new_end = new_end.max(covered_end);
        }
        self.covered.insert(new_start, new_end);
    }

    fn overlaps_covered(&self, start: usize, end: usize) -> bool {
        if end <= start {
            return false;
        }
        match self.covered.range(..end).next_back() {
            Some((_, covered_end)) => *covered_end > start,
            None => false,
        }
    }

    fn push_record(&mut self, mut record: RecordView<'static>) {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        if self.unproven {
            record.detail = Some(match record.detail {
                Some(detail) => Cow::Owned(format!("{};{}", record::AV_FALLBACK_UNPROVEN, detail)),
                None => Cow::Borrowed(record::AV_FALLBACK_UNPROVEN),
            });
        }
        self.records.push(record);
    }

    /// Segment の子を歩く。
    fn walk_segment(&mut self, start: usize, end: usize) {
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                // 主経路が壊れた。段階 (3) のバイト走査へ進む（理由はそこで決める）。
                self.fallback_from(cursor, end);
                return;
            };
            let payload_start = cursor + element.header_len;
            let end_pos = match element.size {
                Some(_) => match payload_end(cursor + element.header_len, element.size, end) {
                    Some(end_pos) => end_pos,
                    None => {
                        self.fallback_from(cursor, end);
                        return;
                    }
                },
                // unknown-size のマスター要素は、Cluster に限らず構造的終端で終わりを
                // 決める（子として無効で祖先階層で有効な要素 ID が現れた時点）。
                None => match self.skip_unknown_element(
                    payload_start,
                    end,
                    unknown_size_children(element.id),
                ) {
                    Some(next) => next,
                    None => {
                        if element.id == ID_CLUSTER {
                            self.fallback_from(payload_start, end);
                        } else {
                            self.mark(ScanIncompleteReason::StructureUnresolved);
                        }
                        return;
                    }
                },
            };
            match element.id {
                ID_CLUSTER if element.size.is_none() => {
                    // Cluster の中身は対象外。終端の位置まで読み飛ばす。
                    if end_pos <= cursor {
                        self.mark(ScanIncompleteReason::StructureUnresolved);
                        return;
                    }
                    cursor = end_pos;
                    continue;
                }
                ID_SEEK_HEAD => {
                    self.cover(cursor, end_pos);
                    self.parse_seek_head(payload_start, end_pos);
                }
                ID_INFO => {
                    self.cover(cursor, end_pos);
                    self.parse_info(payload_start, end_pos);
                }
                ID_TAGS => {
                    self.cover(cursor, end_pos);
                    if !self.parsed_tags.contains(&cursor) {
                        self.parsed_tags.insert(cursor);
                        self.parse_tags(payload_start, end_pos);
                    }
                }
                _ => {}
            }
            if end_pos <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = end_pos;
        }
    }

    /// unknown-size のマスター要素を構造的終端まで読み飛ばし、終わる位置を返す。
    ///
    /// その階層の子として無効（`child_ids` に無い）で祖先（Segment）で有効な要素 ID が
    /// 現れた時点で終端したとみなす。Void と CRC-32 は全階層で有効なため終端の合図に
    /// しない。
    fn skip_unknown_element(
        &mut self,
        start: usize,
        end: usize,
        child_ids: &[u64],
    ) -> Option<usize> {
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return None;
            }
            let element = read_element(self.bytes, cursor, end)?;
            // Void / CRC-32 は全階層で有効。終端の合図にはならない。
            if element.id == ID_VOID || element.id == ID_CRC32 {
                cursor = cursor.checked_add(element.header_len)?;
                cursor = cursor.checked_add(usize::try_from(element.size?).ok()?)?;
                if cursor > end {
                    return None;
                }
                continue;
            }
            if SEGMENT_CHILD_IDS.contains(&element.id) && !child_ids.contains(&element.id) {
                return Some(cursor);
            }
            // その階層の子（または未知の ID）はサイズで読み飛ばす。
            let size = usize::try_from(element.size?).ok()?;
            cursor = cursor.checked_add(element.header_len)?.checked_add(size)?;
            if cursor > end {
                return None;
            }
        }
        Some(end)
    }

    /// `SeekHead`。`SeekPosition` は Segment のデータ先頭からの相対位置である。
    fn parse_seek_head(&mut self, start: usize, end: usize) {
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if element.id == ID_SEEK {
                self.parse_seek_entry(cursor + element.header_len, element_end);
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }
    }

    fn parse_seek_entry(&mut self, start: usize, end: usize) {
        let mut seek_id: Option<Vec<u8>> = None;
        let mut position: Option<u64> = None;
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                return;
            };
            let payload = &self.bytes[cursor + element.header_len..element_end];
            match element.id {
                ID_SEEK_ID => seek_id = Some(payload.to_vec()),
                ID_SEEK_POSITION => position = read_uint(payload),
                _ => {}
            }
            if element_end <= cursor {
                return;
            }
            cursor = element_end;
        }
        let (Some(seek_id), Some(position)) = (seek_id, position) else {
            return;
        };
        if seek_id != TAGS_ID_BYTES {
            return;
        }
        // ジャンプ先は「Segment データ先頭＋SeekPosition」。
        let target = match usize::try_from(position)
            .ok()
            .and_then(|position| self.segment_data_start.checked_add(position))
        {
            Some(target) => target,
            None => return,
        };
        // ジャンプ先は Segment のデータ範囲内に限る（範囲外は末尾ゴミや別 Segment）。
        if target < self.segment_data_start
            || target >= self.segment_data_end
            || target >= self.bytes.len()
            || self.parsed_tags.contains(&target)
        {
            return;
        }
        let Some(element) = read_element(self.bytes, target, self.bytes.len()) else {
            return;
        };
        if element.id != ID_TAGS {
            return;
        }
        let Some(element_end) = payload_end(target + element.header_len, element.size, self.bytes.len()) else {
            return;
        };
        if self.overlaps_covered(target, element_end) {
            return;
        }
        self.cover(target, element_end);
        self.parsed_tags.insert(target);
        self.parse_tags(target + element.header_len, element_end);
    }

    /// Segment `Info` の `Title` / `MuxingApp` / `WritingApp` を付随レコードにする。
    fn parse_info(&mut self, start: usize, end: usize) {
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let key = match element.id {
                ID_TITLE => Some("Title"),
                ID_MUXING_APP => Some("MuxingApp"),
                ID_WRITING_APP => Some("WritingApp"),
                _ => None,
            };
            if let Some(key) = key {
                let value = &self.bytes[cursor + element.header_len..element_end];
                self.emit_segment_info(key, value);
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }
    }

    fn emit_segment_info(&mut self, key: &str, value: &[u8]) {
        let entry = av_keys::lookup_ignore_ascii_case(key);
        let label = entry.map_or(key, |entry| entry.label).to_owned();
        let mut tokens = DetailTokens::new();
        tokens.push_token("origin=segment-info");
        self.push_record(RecordView {
            source: Source::MatroskaTag,
            label: Cow::Owned(label),
            body: Cow::Owned(decode_text(value)),
            keyword: Some(Cow::Owned(key.to_owned())),
            detail: tokens.finish(),
        });
    }

    /// `Tags` 要素。複数の `Tag` を全て読む。
    fn parse_tags(&mut self, start: usize, end: usize) {
        if end.saturating_sub(start) > MAX_BLOCK_BYTES {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let mut cursor = start;
        let mut emitted = 0usize;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if element.id == ID_TAG {
                self.parse_tag(
                    cursor + element.header_len,
                    element_end,
                    &mut emitted,
                    0,
                );
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }
    }

    fn parse_tag(&mut self, start: usize, end: usize, emitted: &mut usize, depth: usize) {
        if depth > MAX_DEPTH {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        // `Targets` を先に読み、続けて `SimpleTag` を読む（順序に依存しない）。
        let mut target = TargetInfo::None;
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if element.id == ID_TARGETS {
                target = self.parse_targets(cursor + element.header_len, element_end);
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if element.id == ID_SIMPLE_TAG {
                self.parse_simple_tag(
                    cursor + element.header_len,
                    element_end,
                    &target,
                    emitted,
                    depth + 1,
                );
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }
    }

    fn parse_targets(&mut self, start: usize, end: usize) -> TargetInfo {
        let mut target_type: Option<String> = None;
        let mut target_type_value: Option<u64> = None;
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return TargetInfo::None;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                // 対象情報が読めないままレコードを出すと、Track 限定のタグを
                // Segment 全体対象のように見せてしまう。
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return TargetInfo::None;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return TargetInfo::None;
            };
            let payload = &self.bytes[cursor + element.header_len..element_end];
            match element.id {
                ID_TARGET_TYPE => {
                    let text = String::from_utf8_lossy(payload)
                        .trim_end_matches('\0')
                        .to_owned();
                    if !text.is_empty() {
                        target_type = Some(text);
                    }
                }
                ID_TARGET_TYPE_VALUE => target_type_value = read_uint(payload),
                _ => {}
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return TargetInfo::None;
            }
            cursor = element_end;
        }
        match (target_type, target_type_value) {
            (Some(value), _) => {
                // サニタイズ後長は Targets 要素ごとに 1 回だけ計算してキャッシュする。
                let (sanitized_len, changed) = sanitized_len_and_changed(&value);
                TargetInfo::Type(SanitizedTargetType {
                    value,
                    sanitized_len,
                    changed,
                })
            }
            (None, Some(value)) => TargetInfo::Value(value),
            (None, None) => TargetInfo::None,
        }
    }

    fn parse_simple_tag(
        &mut self,
        start: usize,
        end: usize,
        target: &TargetInfo,
        emitted: &mut usize,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let mut name: Option<String> = None;
        let mut text: Option<Vec<u8>> = None;
        let mut binary_len: Option<usize> = None;
        let mut nested: Vec<(usize, usize)> = Vec::new();
        let mut cursor = start;
        while cursor < end {
            if !self.tick() {
                return;
            }
            let Some(element) = read_element(self.bytes, cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let payload_start = cursor + element.header_len;
            match element.id {
                ID_TAG_NAME => {
                    name = Some(
                        String::from_utf8_lossy(&self.bytes[payload_start..element_end])
                            .trim_end_matches('\0')
                            .to_owned(),
                    );
                }
                ID_TAG_STRING => text = Some(self.bytes[payload_start..element_end].to_vec()),
                ID_TAG_BINARY => binary_len = Some(element_end - payload_start),
                ID_SIMPLE_TAG => nested.push((payload_start, element_end)),
                ID_TAG_LANGUAGE => {}
                _ => {}
            }
            if element_end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = element_end;
        }

        if let Some(name) = name {
            if text.is_some() || binary_len.is_some() {
                self.emit_tag(&name, text.as_deref(), binary_len, target, emitted);
            }
        }

        for (nested_start, nested_end) in nested {
            self.parse_simple_tag(nested_start, nested_end, target, emitted, depth + 1);
        }
    }

    fn emit_tag(
        &mut self,
        name: &str,
        text: Option<&[u8]>,
        binary_len: Option<usize>,
        target: &TargetInfo,
        emitted: &mut usize,
    ) {
        if *emitted >= MAX_TAGS_PER_BLOCK {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        // 複製・復号の前に長さからコストを計算して予算判定する。
        let entry = av_keys::lookup_ignore_ascii_case(name);
        let label_len = entry.map_or(name.len(), |entry| entry.label.len());
        let mut token_count = 0usize;
        let mut token_sum = 0usize;
        let mut sanitized = false;
        match target {
            TargetInfo::Type(target_type) => {
                token_count += 1;
                token_sum = token_sum
                    .saturating_add("target-type=".len() + target_type.sanitized_len);
                sanitized |= target_type.changed;
            }
            TargetInfo::Value(value) => {
                token_count += 1;
                token_sum = token_sum
                    .saturating_add(format!("target-type-value={value}").len());
            }
            TargetInfo::None => {}
        }
        if text.is_none() {
            token_count += 1;
            token_sum = token_sum
                .saturating_add(format!("bytes={}", binary_len.unwrap_or(0)).len());
        }
        if sanitized {
            token_count += 1;
            token_sum = token_sum.saturating_add("sanitized".len());
        }
        let detail_cost = token_sum.saturating_add(token_count.saturating_sub(1));
        let mut clone_cost = label_len
            .saturating_add(name.len())
            .saturating_add(detail_cost);
        if self.unproven {
            clone_cost = clone_cost.saturating_add(if detail_cost > 0 {
                record::AV_FALLBACK_UNPROVEN.len() + 1
            } else {
                record::AV_FALLBACK_UNPROVEN.len()
            });
        }
        if !self.clone_budget.try_charge(clone_cost) {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let label = entry.map_or(name, |entry| entry.label).to_owned();
        let mut tokens = DetailTokens::new();
        match target {
            TargetInfo::Type(target_type) => {
                tokens.push_value("target-type", &target_type.value)
            }
            TargetInfo::Value(value) => tokens.push_number("target-type-value", *value),
            TargetInfo::None => {}
        }
        let body = match text {
            Some(bytes) => decode_text(bytes),
            None => {
                // バイナリ値は本文を載せず、存在＋バイト長を detail に入れる。
                tokens.push_number("bytes", binary_len.unwrap_or(0) as u64);
                String::new()
            }
        };
        *emitted += 1;
        self.push_record(RecordView {
            source: Source::MatroskaTag,
            label: Cow::Owned(label),
            body: Cow::Owned(body),
            keyword: Some(Cow::Owned(name.to_owned())),
            detail: tokens.finish(),
        });
    }

    /// 段階 (3): `Tags` 要素 ID のバイト走査フォールバック。
    fn fallback_from(&mut self, start: usize, segment_end: usize) {
        let search_end = segment_end.min(self.bytes.len());
        let mut search_from = start;
        let mut tried = 0usize;
        while tried < MAX_FALLBACK_CANDIDATES && search_from < search_end {
            let Some(relative) =
                memchr::memmem::find(&self.bytes[search_from..search_end], &TAGS_ID_BYTES)
            else {
                break;
            };
            let found = search_from + relative;
            search_from = found + TAGS_ID_BYTES.len();
            tried += 1;
            if self.parsed_tags.contains(&found) {
                continue;
            }
            // 候補要素も Segment の終端内に収まるものだけを対象にする
            // （後続 Segment の共通末尾を越えて検証しない）。
            let Some(element) = read_element(self.bytes, found, search_end) else {
                continue;
            };
            if element.id != ID_TAGS {
                continue;
            }
            let Some(element_end) = payload_end(found + element.header_len, element.size, search_end) else {
                continue;
            };
            if self.overlaps_covered(found, element_end) {
                continue;
            }
            if !validate_tags(
                self.bytes,
                found + element.header_len,
                element_end,
                &mut self.steps,
            ) {
                if self.steps >= MAX_ELEMENT_STEPS {
                    // 検証歩数もファイル全体の歩数上限に課金する。上限到達で
                    // 候補探索を打ち切り、上限打ち切りとして未完を立てる。
                    self.mark(ScanIncompleteReason::LimitReached);
                    return;
                }
                continue;
            }
            self.cover(found, element_end);
            self.parsed_tags.insert(found);
            self.unproven = true;
            self.mark(ScanIncompleteReason::StructureUnresolved);
            self.parse_tags(found + element.header_len, element_end);
            return;
        }
        // 候補を採用できなかった場合は「構造の未解決」ではなく到達不能として返す。
        self.mark(ScanIncompleteReason::FallbackNotFound);
    }
}

/// テキスト値を復号する。壊れた箇所は lossy 変換で残し、末尾の NUL パディングは落とす。
fn decode_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.trim_end_matches('\0').to_owned()
}

/// `Tag` の `Targets`。
enum TargetInfo {
    None,
    Type(SanitizedTargetType),
    Value(u64),
}

/// `TargetType` の文字列と、事前計算したサニタイズ後長。
struct SanitizedTargetType {
    value: String,
    sanitized_len: usize,
    changed: bool,
}

fn read_uint(payload: &[u8]) -> Option<u64> {
    if payload.is_empty() || payload.len() > 8 {
        return None;
    }
    let mut value = 0u64;
    for byte in payload {
        value = (value << 8) | u64::from(*byte);
    }
    Some(value)
}

/// フォールバック候補としての `Tags` 要素の構造検証。
///
/// 宣言サイズ内で子が過不足なく解析でき、`Tag`→`SimpleTag` が1件以上あり、
/// 全ての `TagName` が妥当な UTF-8 で印字可能であること。
fn validate_tags(bytes: &[u8], start: usize, end: usize, steps: &mut usize) -> bool {
    let mut cursor = start;
    let mut saw_tag = false;
    let mut saw_simple_tag = false;
    while cursor < end {
        if !tick_validation(steps) {
            return false;
        }
        let Some(element) = read_element(bytes, cursor, end) else {
            return false;
        };
        let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
            return false;
        };
        if element.id == ID_TAG {
            saw_tag = true;
            if !validate_tag(
                bytes,
                cursor + element.header_len,
                element_end,
                &mut saw_simple_tag,
                steps,
            ) {
                return false;
            }
        } else if element.id != ID_VOID && element.id != ID_CRC32 {
            return false;
        }
        if element_end <= cursor {
            return false;
        }
        cursor = element_end;
    }
    saw_tag && saw_simple_tag && cursor == end
}

fn validate_tag(
    bytes: &[u8],
    start: usize,
    end: usize,
    saw_simple_tag: &mut bool,
    steps: &mut usize,
) -> bool {
    let mut cursor = start;
    let mut saw_simple_here = false;
    while cursor < end {
        if !tick_validation(steps) {
            return false;
        }
        let Some(element) = read_element(bytes, cursor, end) else {
            return false;
        };
        let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
            return false;
        };
        match element.id {
            ID_SIMPLE_TAG => {
                saw_simple_here = true;
                if !validate_simple_tag(bytes, cursor + element.header_len, element_end, 1, steps)
                {
                    return false;
                }
            }
            ID_TARGETS | ID_VOID | ID_CRC32 => {}
            _ => return false,
        }
        if element_end <= cursor {
            return false;
        }
        cursor = element_end;
    }
    *saw_simple_tag |= saw_simple_here;
    cursor == end
}

fn validate_simple_tag(
    bytes: &[u8],
    start: usize,
    end: usize,
    depth: usize,
    steps: &mut usize,
) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    let mut cursor = start;
    while cursor < end {
        if !tick_validation(steps) {
            return false;
        }
        let Some(element) = read_element(bytes, cursor, end) else {
            return false;
        };
        let Some(element_end) = payload_end(cursor + element.header_len, element.size, end) else {
            return false;
        };
        let payload_start = cursor + element.header_len;
        match element.id {
            ID_TAG_NAME => {
                // 存在する TagName は妥当な UTF-8 で印字可能であること。長さ比例の
                // 走査コストも歩数予算へ換算して課金する（64 バイトあたり 1 歩）。
                let name_len = element_end - payload_start;
                let scan_steps = name_len.div_ceil(64);
                *steps = steps.saturating_add(scan_steps);
                if *steps > MAX_ELEMENT_STEPS {
                    *steps = MAX_ELEMENT_STEPS;
                    return false;
                }
                if !is_printable_name(&bytes[payload_start..element_end]) {
                    return false;
                }
            }
            ID_TAG_STRING | ID_TAG_BINARY | ID_TAG_LANGUAGE | ID_VOID | ID_CRC32 => {}
            ID_SIMPLE_TAG => {
                if !validate_simple_tag(bytes, payload_start, element_end, depth + 1, steps) {
                    return false;
                }
            }
            _ => return false,
        }
        if element_end <= cursor {
            return false;
        }
        cursor = element_end;
    }
    true
}

/// フォールバック候補の検証ウォークの歩数。上限を超えたら候補を棄却する。
fn tick_validation(steps: &mut usize) -> bool {
    if *steps >= MAX_ELEMENT_STEPS {
        return false;
    }
    *steps += 1;
    true
}

/// TagName が妥当な UTF-8 で印字可能範囲（制御文字なし）か。
fn is_printable_name(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            !text.is_empty()
                && text
                    .chars()
                    .all(|character| !character.is_control() && character != '\u{FFFD}')
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{detect, scan, MatroskaScan, MAX_BLOCK_BYTES, MAX_ELEMENT_STEPS};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::{Source, AV_FALLBACK_UNPROVEN};

    const ID_EBML: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
    const ID_DOCTYPE: [u8; 2] = [0x42, 0x82];
    const ID_SEGMENT: [u8; 4] = [0x18, 0x53, 0x80, 0x67];
    const ID_SEEK_HEAD: [u8; 4] = [0x11, 0x4D, 0x9B, 0x74];
    const ID_SEEK: [u8; 2] = [0x4D, 0xBB];
    const ID_SEEK_ID: [u8; 2] = [0x53, 0xAB];
    const ID_SEEK_POSITION: [u8; 2] = [0x53, 0xAC];
    const ID_INFO: [u8; 4] = [0x15, 0x49, 0xA9, 0x66];
    const ID_TITLE: [u8; 2] = [0x7B, 0xA9];
    const ID_MUXING_APP: [u8; 2] = [0x4D, 0x80];
    const ID_WRITING_APP: [u8; 2] = [0x57, 0x41];
    const ID_TAGS: [u8; 4] = [0x12, 0x54, 0xC3, 0x67];
    const ID_TAG: [u8; 2] = [0x73, 0x73];
    const ID_TARGETS: [u8; 2] = [0x63, 0xC0];
    const ID_TARGET_TYPE_VALUE: [u8; 2] = [0x68, 0xCA];
    const ID_TARGET_TYPE: [u8; 2] = [0x63, 0xCA];
    const ID_SIMPLE_TAG: [u8; 2] = [0x67, 0xC8];
    const ID_TAG_NAME: [u8; 2] = [0x45, 0xA3];
    const ID_TAG_STRING: [u8; 2] = [0x44, 0x87];
    const ID_TAG_BINARY: [u8; 2] = [0x44, 0x85];
    const ID_CLUSTER: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
    const ID_TIMECODE: [u8; 1] = [0xE7];
    const ID_SIMPLE_BLOCK: [u8; 1] = [0xA3];
    const ID_VOID: [u8; 1] = [0xEC];

    // ---- 合成フィクスチャ ----

    /// EBML の可変長整数（要素サイズ）。`fixed` を指定すると固定長で書く。
    fn vint(value: usize, fixed: Option<usize>) -> Vec<u8> {
        let mut length = fixed.unwrap_or(1);
        if fixed.is_none() {
            while length < 8 && value >= (1usize << (7 * length)) - 1 {
                length += 1;
            }
        }
        let mut out = vec![0u8; length];
        let mut rest = value;
        for index in (0..length).rev() {
            out[index] = (rest & 0xFF) as u8;
            rest >>= 8;
        }
        out[0] |= 0x80 >> (length - 1);
        out
    }

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&vint(payload.len(), None));
        out.extend_from_slice(payload);
        out
    }

    /// 固定長のサイズ欄で書く（後の位置計算を安定させるため）。
    fn element_with_size_length(id: &[u8], payload: &[u8], length: usize) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&vint(payload.len(), Some(length)));
        out.extend_from_slice(payload);
        out
    }

    /// unknown-size の要素（サイズ欄は 1 バイトの 0xFF）。
    fn unknown_size_element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.push(0xFF);
        out.extend_from_slice(payload);
        out
    }

    fn ebml_header(doctype: &str) -> Vec<u8> {
        let mut payload = element(&ID_DOCTYPE, doctype.as_bytes());
        payload.extend_from_slice(&element(&[0x42, 0x87], &[4]));
        payload.extend_from_slice(&element(&[0x42, 0x85], &[2]));
        element(&ID_EBML, &payload)
    }

    fn webm(segment_children: &[u8]) -> Vec<u8> {
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(&ID_SEGMENT, segment_children));
        file
    }

    fn simple_tag(name: &str, value: &str) -> Vec<u8> {
        let mut payload = element(&ID_TAG_NAME, name.as_bytes());
        payload.extend_from_slice(&element(&ID_TAG_STRING, value.as_bytes()));
        element(&ID_SIMPLE_TAG, &payload)
    }

    fn tag(tags: &[u8]) -> Vec<u8> {
        element(&ID_TAG, tags)
    }

    fn tags(tag_list: &[u8]) -> Vec<u8> {
        element(&ID_TAGS, tag_list)
    }

    fn info(title: &str) -> Vec<u8> {
        let mut payload = element(&ID_TITLE, title.as_bytes());
        payload.extend_from_slice(&element(&ID_MUXING_APP, b"libfast_meta"));
        payload.extend_from_slice(&element(&ID_WRITING_APP, b"writer"));
        element(&ID_INFO, &payload)
    }

    fn bodies(scan: &MatroskaScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn details(scan: &MatroskaScan) -> Vec<Option<&str>> {
        scan.records.iter().map(|record| record.detail.as_deref()).collect()
    }

    fn keywords(scan: &MatroskaScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.keyword.as_deref())
            .collect()
    }

    // ---- 形式判定 ----

    #[test]
    fn detect_reports_webm_and_mkv_from_the_doctype() {
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(&ID_SEGMENT, &[]));
        assert_eq!(detect(&file), Some(Format::Webm));

        let mut file = ebml_header("matroska");
        file.extend_from_slice(&element(&ID_SEGMENT, &[]));
        assert_eq!(detect(&file), Some(Format::Mkv));

        // DocType が webm でない EBML は Mkv。
        let mut file = ebml_header("my-custom-doctype");
        file.extend_from_slice(&element(&ID_SEGMENT, &[]));
        assert_eq!(detect(&file), Some(Format::Mkv));

        // DocType が無い EBML も Mkv。
        assert_eq!(detect(&element(&ID_EBML, &[])), Some(Format::Mkv));

        assert_eq!(detect(b"\x1A\x45\xDF\xA3"), Some(Format::Mkv));
        assert_eq!(detect(b"RIFF....WAVE"), None);
        assert_eq!(detect(b"\x89PNG"), None);
        assert_eq!(detect(b""), None);
    }

    // ---- Tags ----

    #[test]
    fn reads_tags_under_the_segment_with_uppercase_names() {
        let segment = tags(&tag(&[
            simple_tag("PROMPT", "a cat"),
            simple_tag("WORKFLOW", "{\"nodes\":[]}"),
            simple_tag("ENCODER", "Lavf62.12.102"),
        ]
        .concat()));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(scan.format, Format::Webm);
        assert_eq!(
            bodies(&scan),
            ["a cat", "{\"nodes\":[]}", "Lavf62.12.102"]
        );
        // キーは大文字小文字を区別せずラベル付けするだけ。表記は畳まずに残す。
        assert_eq!(
            keywords(&scan),
            [Some("PROMPT"), Some("WORKFLOW"), Some("ENCODER")]
        );
        assert_eq!(
            scan.records
                .iter()
                .map(|record| record.label.as_ref())
                .collect::<Vec<_>>(),
            ["prompt", "workflow", "Encoder"]
        );
        assert!(scan.records.iter().all(|record| record.source == Source::MatroskaTag));
        assert!(scan.records.iter().all(|record| record.detail.is_none()));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn keeps_tags_that_differ_only_in_case_as_separate_records() {
        let segment = tags(&tag(&[
            simple_tag("prompt", "lower"),
            simple_tag("PROMPT", "upper"),
            simple_tag("Prompt", "mixed"),
        ]
        .concat()));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["lower", "upper", "mixed"]);
        assert_eq!(
            keywords(&scan),
            [Some("prompt"), Some("PROMPT"), Some("Prompt")]
        );
    }

    #[test]
    fn unregistered_tag_names_are_returned_with_a_generic_label() {
        let segment = tags(&tag(&simple_tag("CUSTOM_KEY", "kept")));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.records[0].label, "CUSTOM_KEY");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("CUSTOM_KEY"));
    }

    #[test]
    fn reads_nested_simple_tags() {
        let mut inner = element(&ID_TAG_NAME, b"nested_name");
        inner.extend_from_slice(&element(&ID_TAG_STRING, b"nested value"));
        let nested = element(&ID_SIMPLE_TAG, &inner);
        let mut outer = element(&ID_TAG_NAME, b"outer_name");
        outer.extend_from_slice(&element(&ID_TAG_STRING, b"outer value"));
        outer.extend_from_slice(&nested);
        let segment = tags(&tag(&element(&ID_SIMPLE_TAG, &outer)));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["outer value", "nested value"]);
        assert_eq!(
            keywords(&scan),
            [Some("outer_name"), Some("nested_name")]
        );
    }

    #[test]
    fn reads_every_tags_element() {
        let mut segment = tags(&tag(&simple_tag("PROMPT", "first")));
        segment.extend_from_slice(&element(&ID_VOID, &[0, 0]));
        segment.extend_from_slice(&tags(&tag(&simple_tag("WORKFLOW", "second"))));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["first", "second"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn tag_binary_is_reported_as_presence_with_byte_length() {
        let mut payload = element(&ID_TAG_NAME, b"BINARY_TAG");
        payload.extend_from_slice(&element(&ID_TAG_BINARY, &[1, 2, 3, 4, 5]));
        let segment = tags(&tag(&element(&ID_SIMPLE_TAG, &payload)));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), [""]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("bytes=5"));
    }

    #[test]
    fn targets_are_reported_in_detail() {
        let album = element(
            &ID_TARGETS,
            &element(&ID_TARGET_TYPE, b"ALBUM"),
        );
        let numbered = element(&ID_TARGETS, &element(&ID_TARGET_TYPE_VALUE, &[50]));

        let mut first = album.clone();
        first.extend_from_slice(&element(&ID_SIMPLE_TAG, &{
            let mut payload = element(&ID_TAG_NAME, b"TITLE");
            payload.extend_from_slice(&element(&ID_TAG_STRING, b"album title"));
            payload
        }));
        let mut second = numbered.clone();
        second.extend_from_slice(&element(&ID_SIMPLE_TAG, &{
            let mut payload = element(&ID_TAG_NAME, b"ARTIST");
            payload.extend_from_slice(&element(&ID_TAG_STRING, b"someone"));
            payload
        }));

        let mut segment = tags(&element(&ID_TAG, &first));
        segment.extend_from_slice(&tags(&element(&ID_TAG, &second)));

        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["album title", "someone"]);
        assert_eq!(
            details(&scan),
            [Some("target-type=ALBUM"), Some("target-type-value=50")]
        );
    }

    #[test]
    fn tags_without_targets_have_no_target_detail() {
        let empty_targets = element(&ID_TARGETS, &[]);
        let mut tag_payload = empty_targets;
        tag_payload.extend_from_slice(&element(&ID_SIMPLE_TAG, &{
            let mut payload = element(&ID_TAG_NAME, b"TITLE");
            payload.extend_from_slice(&element(&ID_TAG_STRING, b"a title"));
            payload
        }));
        let segment = tags(&element(&ID_TAG, &tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["a title"]);
        assert_eq!(scan.records[0].detail, None);
    }

    // ---- Segment Info ----

    #[test]
    fn segment_info_records_are_marked_with_their_origin() {
        let mut segment = info("a movie");
        segment.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "a cat"))));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["a movie", "libfast_meta", "writer", "a cat"]);
        assert_eq!(
            keywords(&scan),
            [
                Some("Title"),
                Some("MuxingApp"),
                Some("WritingApp"),
                Some("PROMPT")
            ]
        );
        assert_eq!(
            details(&scan),
            [
                Some("origin=segment-info"),
                Some("origin=segment-info"),
                Some("origin=segment-info"),
                None
            ]
        );
        assert!(scan.records.iter().all(|record| record.source == Source::MatroskaTag));
    }

    // ---- SeekHead ----

    /// `Tags` を Cluster のペイロード内に置き、SeekHead のジャンプだけで到達できる形にする。
    /// `position` は SeekPosition に書く値。
    fn seek_head_fixture(position: impl Fn(usize) -> usize) -> (Vec<u8>, usize) {
        let tags_element = tags(&tag(&simple_tag("PROMPT", "seek prompt")));
        // Cluster のペイロードは「ごみ + Tags」。歩行ではサイズで読み飛ばされる。
        let mut cluster_payload = vec![0u8; 8];
        cluster_payload.extend_from_slice(&tags_element);
        let cluster = element(&ID_CLUSTER, &cluster_payload);

        // SeekPosition は 8 バイト固定にして、位置計算の循環を避ける。
        let seek_id = element(&ID_SEEK_ID, &ID_TAGS);
        let build = |value: usize| -> Vec<u8> {
            let mut seek = seek_id.clone();
            seek.extend_from_slice(&element_with_size_length(
                &ID_SEEK_POSITION,
                &value.to_be_bytes(),
                1,
            ));
            let seek = element(&ID_SEEK, &seek);
            element(&ID_SEEK_HEAD, &seek)
        };
        let seek_head_len = build(0).len();
        let tags_offset = seek_head_len + cluster.len() - tags_element.len();
        let seek_head = build(position(tags_offset));
        assert_eq!(seek_head.len(), seek_head_len, "seek head length must be stable");

        let mut segment = seek_head;
        segment.extend_from_slice(&cluster);
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(&ID_SEGMENT, &segment));
        (file, tags_offset)
    }

    #[test]
    fn seek_position_is_relative_to_the_segment_data_start() {
        // 相対位置（Segment データ先頭基点）で書かれた SeekHead。
        let (file, _) = seek_head_fixture(|offset| offset);
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["seek prompt"]);
        assert_eq!(scan.incomplete, None);
        assert_eq!(scan.records[0].detail, None);
    }

    #[test]
    fn seek_position_taken_as_an_absolute_offset_finds_nothing() {
        // Segment のデータ先頭は EBML ヘッダの後ろにあるため、絶対位置として解釈すると
        // 別の位置を指す。「Segment データ先頭＋SeekPosition」でなければ読めないことの固定。
        let (file, offset) = seek_head_fixture(|offset| offset);
        let data_start = ebml_header("webm").len() + ID_SEGMENT.len() + vint(0, None).len();
        assert!(data_start > 0);
        let (absolute_file, _) = seek_head_fixture(|_| data_start + offset);
        let absolute_scan = scan(&absolute_file).expect("matroska");
        assert!(
            absolute_scan.records.is_empty(),
            "records: {:?}",
            bodies(&absolute_scan)
        );
        assert_eq!(absolute_scan.incomplete, None);

        // 元のフィクスチャでは読めていること（上の空振りが位置のせいであること）を確認。
        let relative_scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&relative_scan), ["seek prompt"]);
    }

    // ---- unknown-size ----

    #[test]
    fn structural_termination_advances_past_an_unknown_size_cluster() {
        let mut cluster_payload = element(&ID_TIMECODE, &[0]);
        cluster_payload.extend_from_slice(&element(&ID_SIMPLE_BLOCK, &[0x81, 1, 2, 3]));
        let cluster = unknown_size_element(&ID_CLUSTER, &cluster_payload);

        let mut segment = cluster;
        segment.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "after cluster"))));
        let scan = scan(&webm(&segment)).expect("matroska");
        // 構造規則に基づく経路なので通常の完了として扱う（未完にしない）。
        assert_eq!(bodies(&scan), ["after cluster"]);
        assert_eq!(scan.incomplete, None);
        assert_eq!(scan.records[0].detail, None);
    }

    #[test]
    fn structural_termination_handles_an_unknown_size_segment() {
        let cluster = unknown_size_element(
            &ID_CLUSTER,
            &element(&ID_SIMPLE_BLOCK, &[0x81, 1, 2, 3]),
        );
        let mut segment_payload = cluster;
        segment_payload.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "live prompt"))));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&unknown_size_element(&ID_SEGMENT, &segment_payload));
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["live prompt"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn unknown_size_info_terminates_so_later_tags_are_read() {
        // Info が unknown-size。子として無効で Segment 子の Tags が現れた時点で終端。
        let mut info_payload = element(&ID_TITLE, b"a title");
        info_payload.extend_from_slice(&element(&ID_MUXING_APP, b"muxer"));
        let mut segment = unknown_size_element(&ID_INFO, &info_payload);
        segment.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "after info"))));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["a title", "muxer", "after info"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn unknown_size_seek_head_terminates_so_later_tags_are_read() {
        // SeekHead が unknown-size（中身は空）。次の Tags で終端する。
        let mut segment = unknown_size_element(&ID_SEEK_HEAD, &[]);
        segment.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "after seek head"))));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["after seek head"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn a_truncated_top_level_walk_before_the_segment_is_reported_incomplete() {
        // EBML ヘッダの直後が読めないバイト列。
        let mut file = ebml_header("webm");
        file.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_truncated_segment_header_is_reported_incomplete() {
        // EBML ヘッダ＋Segment の ID だけ（サイズ欄が無い）。
        let mut file = ebml_header("webm");
        file.extend_from_slice(&ID_SEGMENT);
        let scan = scan(&file).expect("matroska");
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_segment_size_beyond_the_file_is_reported_incomplete() {
        // Segment の宣言サイズが実ファイル長を超える（切り詰め）。
        let segment_payload = tags(&tag(&simple_tag("PROMPT", "a prompt")));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&ID_SEGMENT);
        file.extend_from_slice(&vint(segment_payload.len() + 1000, None));
        file.extend_from_slice(&segment_payload);
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["a prompt"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- バイト走査フォールバック ----

    /// unknown-size Cluster の内側に、構造的終端を失敗させる壊れた要素を置き、
    /// そのうしろに `Tags` を置く（構造では到達できず、バイト走査だけが拾える）。
    fn fallback_fixture(tag_name: &[u8], tag_value: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&element(&ID_TIMECODE, &[0]));
        payload.extend_from_slice(&element(&ID_SIMPLE_BLOCK, &[0x81, 1, 2, 3]));
        // サイズ欄が Segment の残量を超える要素。ここで構造的終端に失敗する。
        payload.extend_from_slice(&ID_CLUSTER);
        payload.extend_from_slice(&vint(usize::MAX / 2, None));
        let mut simple = element(&ID_TAG_NAME, tag_name);
        simple.extend_from_slice(&element(&ID_TAG_STRING, tag_value.as_bytes()));
        payload.extend_from_slice(&tags(&tag(&element(&ID_SIMPLE_TAG, &simple))));
        let cluster = unknown_size_element(&ID_CLUSTER, &payload);
        webm(&cluster)
    }

    #[test]
    fn byte_scan_fallback_recovers_tags_and_marks_them_unproven() {
        let file = fallback_fixture(b"PROMPT", "fallback prompt");
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["fallback prompt"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn byte_scan_fallback_rejects_candidates_with_invalid_tag_names() {
        // TagName に制御文字（0x7F）を含むため、候補として採用しない。
        let file = fallback_fixture(b"BAD\x7FNAME", "should not be read");
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty(), "records: {:?}", bodies(&scan));
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::FallbackNotFound)
        );
    }

    #[test]
    fn cluster_payload_signature_never_yields_unmarked_records() {
        // サイズ既知の Cluster の中に、構造として妥当な `Tags` 要素を置く。
        // 主経路はサイズで読み飛ばすため、フォールバックが走った場合だけ拾われる。
        let fake_tags = tags(&tag(&simple_tag("PROMPT", "fake payload prompt")));
        let mut cluster_payload = fake_tags;
        cluster_payload.extend_from_slice(&[0u8; 4]);
        let cluster = element(&ID_CLUSTER, &cluster_payload);

        // 正常な構造。Cluster の中身は読まない。
        let mut segment = cluster.clone();
        segment.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "real prompt"))));
        let structural_scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&structural_scan), ["real prompt"]);
        assert_eq!(structural_scan.incomplete, None);

        // 歩行を壊してフォールバックを走らせても、印の無いレコードは出ない。
        let mut broken = ID_CLUSTER.to_vec();
        broken.extend_from_slice(&vint(usize::MAX / 2, None));
        broken.extend_from_slice(&cluster);
        let fallback_scan = scan(&webm(&broken)).expect("matroska");
        assert!(
            !fallback_scan.records.is_empty(),
            "the fallback is expected to pick the payload signature"
        );
        for record in &fallback_scan.records {
            assert!(
                record.detail.as_deref().is_some_and(|detail| detail
                    .split(';')
                    .any(|token| token == AV_FALLBACK_UNPROVEN)),
                "unmarked record: {record:?}"
            );
        }
        assert_eq!(
            fallback_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_seek_position_outside_the_segment_is_not_used() {
        // 前の Segment の末尾に本物そっくりの Tags を置き、2 番目の Segment の
        // SeekHead がそこを指す。範囲外なのでジャンプしない。
        let decoy_tags = tags(&tag(&simple_tag("PROMPT", "decoy")));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(&ID_SEGMENT, &decoy_tags));

        // 2 番目の Segment。SeekHead の SeekPosition は「Segment データ先頭＋位置」で
        // 範囲外（負方向）を指す。
        let seek_id = element(&ID_SEEK_ID, &ID_TAGS);
        let mut seek = seek_id;
        seek.extend_from_slice(&element_with_size_length(
            &ID_SEEK_POSITION,
            &(u32::MAX as u64 - 8).to_be_bytes(),
            1,
        ));
        let seek = element(&ID_SEEK, &seek);
        let seek_head = element(&ID_SEEK_HEAD, &seek);
        let segment_payload = [seek_head, tags(&tag(&simple_tag("WORKFLOW", "real")))].concat();
        file.extend_from_slice(&element(&ID_SEGMENT, &segment_payload));

        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["decoy", "real"]);
        // 構造で確定した 2 個目の Tags に印が付かない。
        assert_eq!(scan.records[1].detail, None);
    }

    #[test]
    fn a_broken_targets_element_is_reported_incomplete() {
        // Targets の中身が要素として読めない（ID の途中で終わる）。
        let mut tag_payload = element(&ID_TARGETS, &[0x63, 0xC5]);
        tag_payload.extend_from_slice(&element(&ID_SIMPLE_TAG, &{
            let mut payload = element(&ID_TAG_NAME, b"TITLE");
            payload.extend_from_slice(&element(&ID_TAG_STRING, b"a title"));
            payload
        }));
        let segment = tags(&element(&ID_TAG, &tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["a title"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn fallback_records_do_not_mark_a_later_structural_segment() {
        // 1 番目の Segment は歩行が壊れて Tags をバイト走査で回収する。
        let mut broken_payload = element(&ID_TIMECODE, &[0]);
        broken_payload.extend_from_slice(&ID_CLUSTER);
        broken_payload.extend_from_slice(&vint(usize::MAX / 2, None));
        broken_payload.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "recovered"))));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &unknown_size_element(&ID_CLUSTER, &broken_payload),
        ));
        // 2 番目の Segment は構造的に正常。
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &tags(&tag(&simple_tag("WORKFLOW", "structural"))),
        ));

        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["recovered", "structural"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(scan.records[1].detail, None);
    }

    #[test]
    fn a_nameless_nested_simple_tag_does_not_reject_its_fallback_candidate() {
        // 歩行を壊してフォールバックを走らせる。Tags の中の入れ子 SimpleTag 1 件だけ
        // TagName を欠く。
        let unnamed_nested = element(&ID_SIMPLE_TAG, &element(&ID_TAG_STRING, b"nameless"));

        let mut simple = element(&ID_TAG_NAME, b"PROMPT");
        simple.extend_from_slice(&element(&ID_TAG_STRING, b"kept prompt"));
        simple.extend_from_slice(&unnamed_nested);
        let tags_element = tags(&tag(&element(&ID_SIMPLE_TAG, &simple)));

        let mut payload = ID_CLUSTER.to_vec();
        payload.extend_from_slice(&vint(usize::MAX / 2, None));
        payload.extend_from_slice(&tags_element);
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &unknown_size_element(&ID_CLUSTER, &payload),
        ));
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["kept prompt"]);
        assert_eq!(scan.records[0].detail.as_deref(), Some(AV_FALLBACK_UNPROVEN));
    }

    #[test]
    fn a_huge_fake_tags_candidate_is_rejected_without_a_long_validation_walk() {
        // 2 バイトの Void 子を大量に並べた偽 Tags。検証ウォークは歩数上限で打ち切る。
        let void_count = 1_200_000usize;
        let mut payload = Vec::with_capacity(void_count * 2);
        for _ in 0..void_count {
            payload.extend_from_slice(&[0xEC, 0x80]);
        }
        let fake = element(&ID_TAGS, &payload);

        let mut walk_payload = ID_CLUSTER.to_vec();
        walk_payload.extend_from_slice(&vint(usize::MAX / 2, None));
        walk_payload.extend_from_slice(&fake);
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &unknown_size_element(&ID_CLUSTER, &walk_payload),
        ));
        let started = std::time::Instant::now();
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert!(
            started.elapsed().as_secs() < 10,
            "validation walk took {:?}",
            started.elapsed()
        );
    }

    // ---- 上限 ----

    #[test]
    fn tags_block_larger_than_the_limit_is_skipped_as_incomplete() {
        let payload = vec![0u8; MAX_BLOCK_BYTES + 1];
        let segment = element(&ID_TAGS, &payload);
        let scan = scan(&webm(&segment)).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn tag_count_limit_truncates_the_block_as_incomplete() {
        let mut tag_payload = Vec::new();
        for index in 0..4097 {
            tag_payload.extend_from_slice(&simple_tag(
                &format!("KEY{index}"),
                &format!("v{index}"),
            ));
        }
        let segment = tags(&tag(&tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn long_target_type_counts_toward_the_clone_budget() {
        let target_type = "T".repeat(8 * 1024 * 1024);
        let mut tag_payload =
            element(&ID_TARGETS, &element(&ID_TARGET_TYPE, target_type.as_bytes()));
        for index in 0..10 {
            tag_payload.extend_from_slice(&simple_tag("K", &format!("v{index}")));
        }
        let segment = tags(&tag(&tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        // target-type= トークン（8 MiB）をレコードごとに複製するため 7 件で打ち切り。
        assert_eq!(scan.records.len(), 7);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert_eq!(bodies(&scan), ["v0", "v1", "v2", "v3", "v4", "v5", "v6"]);
        assert!(scan.records[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("target-type=")));
    }

    fn nested_simple_document(depth: usize) -> Vec<u8> {
        let mut payload = element(&ID_TAG_NAME, b"NAME");
        payload.extend_from_slice(&element(&ID_TAG_STRING, b"v"));
        let mut nested = element(&ID_SIMPLE_TAG, &payload);
        for _ in 1..depth {
            nested = element(&ID_SIMPLE_TAG, &nested);
        }
        tag(&nested)
    }

    #[test]
    fn validation_simple_tag_depth_limit_matches_parser() {
        let ok_doc = nested_simple_document(16);
        let mut steps = 0usize;
        assert!(super::validate_tags(&ok_doc, 0, ok_doc.len(), &mut steps));
        let boundary_doc = nested_simple_document(17);
        let mut steps = 0usize;
        assert!(!super::validate_tags(&boundary_doc, 0, boundary_doc.len(), &mut steps));
        let deep_doc = nested_simple_document(20);
        let mut steps = 0usize;
        assert!(!super::validate_tags(&deep_doc, 0, deep_doc.len(), &mut steps));
    }

    #[test]
    fn fallback_validation_rejects_deeply_nested_candidate_without_abort() {
        let mut tag_payload = element(&ID_TAG_NAME, b"NAME");
        tag_payload.extend_from_slice(&element(&ID_TAG_STRING, b"v"));
        let mut nested = element(&ID_SIMPLE_TAG, &tag_payload);
        for _ in 1..20 {
            nested = element(&ID_SIMPLE_TAG, &nested);
        }
        let mut payload = ID_CLUSTER.to_vec();
        payload.extend_from_slice(&vint(usize::MAX / 2, None));
        payload.extend_from_slice(&tags(&tag(&nested)));
        // 深い候補の後ろに正規候補を置き、棄却後に探索が継続して採用することを固定する。
        payload.extend_from_slice(&tags(&tag(&simple_tag("PROMPT", "kept"))));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &unknown_size_element(&ID_CLUSTER, &payload),
        ));
        let scan = scan(&file).expect("matroska");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
    }

    #[test]
    fn validation_steps_share_the_file_wide_step_budget() {
        // Segment1 のフォールバック候補検証で歩数上限を使い切り、Segment2 の正常な
        // Tags へ進まない（検証を別予算にすると Segment2 のレコードが出る）。
        let mut tag_payload = Vec::with_capacity(1_000_010 * 2);
        for _ in 0..1_000_010 {
            tag_payload.extend_from_slice(&[0xEC, 0x80]); // Void 要素
        }
        let mut cluster_payload = ID_CLUSTER.to_vec();
        cluster_payload.extend_from_slice(&vint(usize::MAX / 2, None));
        cluster_payload.extend_from_slice(&tags(&tag(&tag_payload)));
        let mut file = ebml_header("webm");
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &unknown_size_element(&ID_CLUSTER, &cluster_payload),
        ));
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &tags(&tag(&simple_tag("PROMPT", "later"))),
        ));
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn detect_stops_ebml_header_walk_at_the_step_limit() {
        // DocType webm → 上限を超える Void → DocType matroska は、上限で打ち切るため webm。
        let mut header_payload = element(&ID_DOCTYPE, b"webm");
        let void = [0xECu8, 0x80];
        header_payload.reserve((MAX_ELEMENT_STEPS + 2) * void.len());
        for _ in 0..MAX_ELEMENT_STEPS {
            header_payload.extend_from_slice(&void);
        }
        header_payload.extend_from_slice(&element(&ID_DOCTYPE, b"matroska"));
        let file = element(&ID_EBML, &header_payload);
        assert_eq!(super::detect(&file), Some(Format::Webm));
    }

    #[test]
    fn detect_reads_a_later_doctype_exactly_at_the_step_limit() {
        // 総要素数がちょうど上限（webm + Void MAX-2 + matroska）なら後方の DocType を採用。
        let mut header_payload = element(&ID_DOCTYPE, b"webm");
        let void = [0xECu8, 0x80];
        header_payload.reserve((MAX_ELEMENT_STEPS + 2) * void.len());
        for _ in 0..MAX_ELEMENT_STEPS - 2 {
            header_payload.extend_from_slice(&void);
        }
        header_payload.extend_from_slice(&element(&ID_DOCTYPE, b"matroska"));
        let file = element(&ID_EBML, &header_payload);
        assert_eq!(super::detect(&file), Some(Format::Mkv));
    }

    #[test]
    fn validation_tick_is_required_at_each_hierarchy() {
        // (1) Tags 直下の Void で validate_tags の tick が効くこと。
        let mut doc = Vec::new();
        for _ in 0..100 {
            doc.extend_from_slice(&[0xEC, 0x80]);
        }
        doc.extend_from_slice(&tag(&simple_tag("PROMPT", "v")));
        let mut steps = MAX_ELEMENT_STEPS - 100;
        assert!(!super::validate_tags(&doc, 0, doc.len(), &mut steps));

        // (2) SimpleTag 直下の Void で validate_simple_tag の tick が効くこと。
        let mut simple_payload = element(&ID_TAG_NAME, b"PROMPT");
        for _ in 0..100 {
            simple_payload.extend_from_slice(&[0xEC, 0x80]);
        }
        let doc = tag(&element(&ID_SIMPLE_TAG, &simple_payload));
        let mut steps = MAX_ELEMENT_STEPS - 100;
        assert!(!super::validate_tags(&doc, 0, doc.len(), &mut steps));
    }

    #[test]
    fn fallback_candidate_cannot_extend_beyond_segment_end() {
        // 複数 Segment の各末尾に、宣言サイズで共通末尾（巨大 TagName）まで伸びる
        // Tags 候補を置く。候補終端は Segment 終端に限るため検証されず、末尾は採用されない。
        let mut cluster_payload = ID_CLUSTER.to_vec();
        cluster_payload.extend_from_slice(&vint(usize::MAX / 2, None));
        cluster_payload.extend_from_slice(&ID_TAGS);
        cluster_payload.extend_from_slice(&[0u8; 8]); // 固定長 8 バイトサイズ欄（後で埋める）
        let segment_payload = unknown_size_element(&ID_CLUSTER, &cluster_payload);
        let segment = element(&ID_SEGMENT, &segment_payload);
        let mut file = ebml_header("webm");
        file.extend_from_slice(&segment);
        file.extend_from_slice(&segment);
        let tail = tag(&simple_tag(&"A".repeat(1024 * 1024), "v"));
        file.extend_from_slice(&tail);

        // 各 Tags ID の直後の 8 バイトサイズ欄を、ファイル末尾までの長さに埋める。
        let mut search_from = 0usize;
        loop {
            let Some(relative) = file[search_from..]
                .windows(ID_TAGS.len())
                .position(|window| window == ID_TAGS)
            else {
                break;
            };
            let tag_pos = search_from + relative;
            let size_pos = tag_pos + ID_TAGS.len();
            let declared = file.len() - (size_pos + 8);
            let mut encoded = vec![0u8; 8];
            let mut rest = declared;
            for index in (0..8).rev() {
                encoded[index] = (rest & 0xFF) as u8;
                rest >>= 8;
            }
            encoded[0] |= 0x01;
            file[size_pos..size_pos + 8].copy_from_slice(&encoded);
            search_from = size_pos + 8;
        }

        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::FallbackNotFound)
        );
    }

    #[test]
    fn validation_tagname_scan_is_charged_in_steps() {
        // TagName 6400 バイトは 64 バイトあたり 1 歩で 100 歩を消費する。
        // 必要歩数は Tags1＋Tag1＋SimpleTag 内 TagName tick1＋scan100＋TagString tick1 = 104。
        let simple = {
            let mut payload = element(&ID_TAG_NAME, "A".repeat(6400).as_bytes());
            payload.extend_from_slice(&element(&ID_TAG_STRING, b"v"));
            element(&ID_SIMPLE_TAG, &payload)
        };
        let doc = tag(&simple);
        let mut steps = MAX_ELEMENT_STEPS - 104;
        assert!(super::validate_tags(&doc, 0, doc.len(), &mut steps));
        let mut steps = MAX_ELEMENT_STEPS - 103;
        assert!(!super::validate_tags(&doc, 0, doc.len(), &mut steps));
    }

    #[test]
    fn validation_steps_accumulate_across_segments() {
        // 各 Segment の候補検証が約60万歩かかる形を2つ並べる。累積で全体予算に
        // 当たり、2件目の途中で打ち切られて後続の正常 Segment へ進まない。
        let build_broken_segment = || {
            let mut tag_payload = Vec::with_capacity(560_000 * 2);
            for _ in 0..560_000 {
                tag_payload.extend_from_slice(&[0xEC, 0x80]);
            }
            let mut cluster_payload = ID_CLUSTER.to_vec();
            cluster_payload.extend_from_slice(&vint(usize::MAX / 2, None));
            cluster_payload.extend_from_slice(&tags(&tag(&tag_payload)));
            element(
                &ID_SEGMENT,
                &unknown_size_element(&ID_CLUSTER, &cluster_payload),
            )
        };
        let mut file = ebml_header("webm");
        file.extend_from_slice(&build_broken_segment());
        file.extend_from_slice(&build_broken_segment());
        file.extend_from_slice(&element(
            &ID_SEGMENT,
            &tags(&tag(&simple_tag("PROMPT", "after"))),
        ));
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn validate_tags_accepts_exact_remaining_steps_and_rejects_one_less() {
        let doc = tag(&simple_tag("PROMPT", "v"));
        // 必要歩数: Tags 直下 Tag 1＋Tag 直下 SimpleTag 1＋SimpleTag 直下 TagName 1
        // ＋TagString 1＋TagName の 64 バイト換算 1 = 5。
        let mut steps = MAX_ELEMENT_STEPS - 5;
        assert!(super::validate_tags(&doc, 0, doc.len(), &mut steps));
        let mut steps = MAX_ELEMENT_STEPS - 4;
        assert!(!super::validate_tags(&doc, 0, doc.len(), &mut steps));
    }

    #[test]
    fn sanitized_target_type_length_is_cached_per_targets_element() {
        let build_tag = |target_type: &str, value: &str| {
            let mut payload =
                element(&ID_TARGETS, &element(&ID_TARGET_TYPE, target_type.as_bytes()));
            payload.extend_from_slice(&simple_tag("K", value));
            tag(&payload)
        };
        let segment = tags(&[
            build_tag(&"A".repeat(100), "v1"),
            build_tag(&"B".repeat(200), "v2"),
        ]
        .concat());
        crate::record::reset_sanitized_len_calls();
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["v1", "v2"]);
        assert_eq!(crate::record::sanitized_len_call_count(), 2);
    }

    #[test]
    fn many_empty_tags_elements_are_processed_linearly() {
        // 処理量の assert は行わない（時間依存）。二乗化への退行では約50億回の
        // 比較になり実用上破綻する規模で、結果と完了だけを固定する。
        let count = 100_000usize;
        let mut segment = Vec::with_capacity(count * 5);
        for _ in 0..count {
            segment.extend_from_slice(&element(&ID_TAGS, &[]));
        }
        let scan = scan(&webm(&segment)).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn covered_intervals_are_sorted_and_merged() {
        let mut walker = super::Walker::new(&[]);
        walker.cover(0, 5);
        walker.cover(10, 15);
        walker.cover(5, 10);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&0), Some(&15));
        assert!(walker.overlaps_covered(0, 1));
        assert!(walker.overlaps_covered(6, 8));
        assert!(walker.overlaps_covered(14, 16));
        assert!(!walker.overlaps_covered(15, 20));
        assert!(!walker.overlaps_covered(15, 15));

        // 左隣接クエリ（終端＝covered 開始）は重ならない。
        let mut walker = super::Walker::new(&[]);
        walker.cover(5, 10);
        assert!(!walker.overlaps_covered(0, 5));
        assert!(walker.overlaps_covered(0, 6));
        assert!(walker.overlaps_covered(6, 8));
        assert!(!walker.overlaps_covered(10, 12));
        // 包囲マージ・包含挿入。
        walker.cover(4, 12);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&4), Some(&12));
        walker.cover(5, 10);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&4), Some(&12));
        walker.cover(0, 20);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&0), Some(&20));

        // 3 区間以上の包囲マージ（while を if にすると取りこぼす）。
        let mut walker = super::Walker::new(&[]);
        walker.cover(0, 5);
        walker.cover(10, 15);
        walker.cover(20, 25);
        walker.cover(3, 22);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&0), Some(&25));

        // 同開始の挿入（短縮・延長）と空区間。
        let mut walker = super::Walker::new(&[]);
        walker.cover(5, 10);
        walker.cover(5, 8);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&5), Some(&10));
        walker.cover(5, 12);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&5), Some(&12));
        walker.cover(30, 30);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&5), Some(&12));
        assert!(!walker.overlaps_covered(30, 30));

        // 逆転区間は無視、前任なしの複数区間マージ、包含区間内の空クエリ。
        let mut walker = super::Walker::new(&[]);
        walker.cover(10, 20);
        walker.cover(30, 40);
        walker.cover(50, 60);
        walker.cover(30, 20);
        assert_eq!(walker.covered.len(), 3);
        walker.cover(20, 55);
        assert_eq!(walker.covered.len(), 1);
        assert_eq!(walker.covered.get(&10), Some(&60));
        assert!(!walker.overlaps_covered(15, 15));
    }

    #[test]
    fn covered_descending_intervals_do_not_shift_existing_entries() {
        // 降順に 10 万区間を挿入する。Vec への splice 実装では要素移動が二次時間に
        // なるため、BTreeMap 化への退行を検出できる規模（処理時間そのものは assert しない）。
        let count = 100_000usize;
        let mut walker = super::Walker::new(&[]);
        for index in (0..count).rev() {
            walker.cover(index * 10, index * 10 + 5);
        }
        assert_eq!(walker.covered.len(), count);
        assert_eq!(walker.covered.get(&0), Some(&5));
        assert_eq!(walker.covered.get(&((count - 1) * 10)), Some(&((count - 1) * 10 + 5)));
        assert!(walker.overlaps_covered((count - 1) * 10 + 4, count * 10));
        assert!(!walker.overlaps_covered(count * 10, count * 10 + 5));
    }

    #[test]
    fn tag_structure_validation_precedes_record_emission() {
        let mut tag_payload = Vec::new();
        for index in 0..4096 {
            tag_payload.extend_from_slice(&simple_tag("K", &format!("v{index}")));
        }
        // Matroska は Tag 全体を2走査で構造検証してから発行するため、4096 件後の
        // 壊れた要素も構造未解決として検出される。
        tag_payload.extend_from_slice(&[0x67]);
        let segment = tags(&tag(&tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn clone_budget_first_exception_and_zero_cost() {
        // 33 MiB の未登録名（label+keyword で 66 MiB/レコード > 64 MiB）＋小タグ。
        // 1 件目だけが例外で保持され、2 件目は予算超過で棄却される。
        let huge_name = "N".repeat(33 * 1024 * 1024);
        let mut payload = simple_tag(&huge_name, "v0");
        payload.extend_from_slice(&simple_tag("K", "v1"));
        let segment = tags(&tag(&payload));
        let first_scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&first_scan), ["v0"]);
        assert_eq!(first_scan.incomplete, Some(ScanIncompleteReason::LimitReached));

        // 空の名前は label/keyword とも 0 バイト（複製コスト 0）で完了する。
        let mut payload = Vec::new();
        for index in 0..3 {
            payload.extend_from_slice(&simple_tag("", &format!("z{index}")));
        }
        let segment = tags(&tag(&payload));
        let zero = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&zero), ["z0", "z1", "z2"]);
        assert_eq!(zero.incomplete, None);
        assert!(zero
            .records
            .iter()
            .all(|record| record.keyword.as_deref() == Some("")));
    }

    #[test]
    fn clone_budget_zero_cost_consumes_exception_and_survives_exhaustion() {
        // コスト 0 のレコードが初回例外を消費するため、後続の 66 MiB レコードは拒否。
        let huge_name = "N".repeat(33 * 1024 * 1024);
        let segment = tags(
            &[
                tag(&simple_tag("", "zero")),
                tag(&simple_tag(&huge_name, "v")),
            ]
            .concat(),
        );
        let scan_zero_first = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan_zero_first), ["zero"]);
        assert_eq!(scan_zero_first.incomplete, Some(ScanIncompleteReason::LimitReached));

        // 16 MiB 名（32 MiB/レコード）2 件で予算をちょうど使い切り、残 0 でも
        // コスト 0 のレコードは生成できる。
        let name = "N".repeat(16 * 1024 * 1024);
        let mut payload = simple_tag(&name, "a");
        payload.extend_from_slice(&simple_tag(&name, "b"));
        payload.extend_from_slice(&simple_tag("", "zero"));
        let segment = tags(&tag(&payload));
        let zero_after = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&zero_after), ["a", "b", "zero"]);
        assert_eq!(zero_after.incomplete, None);
    }

    #[test]
    fn target_type_length_is_not_rescanned_for_rejected_tags() {
        // 8 MiB の TargetType＋10000 SimpleTag。キャッシュなしでは TargetType 長の
        // 全走査が 10000 回反復される規模。処理時間は assert せず（時間依存）、
        // 件数・理由で規模を固定する。
        let target_type = "T".repeat(8 * 1024 * 1024);
        let mut payload =
            element(&ID_TARGETS, &element(&ID_TARGET_TYPE, target_type.as_bytes()));
        for index in 0..10000 {
            payload.extend_from_slice(&simple_tag("K", &format!("v{index}")));
        }
        let segment = tags(&tag(&payload));
        crate::record::reset_sanitized_len_calls();
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(scan.records.len(), 7);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        // TargetType のサニタイズ後長は Targets 要素ごとに 1 回だけ。
        assert_eq!(crate::record::sanitized_len_call_count(), 1);
    }

    #[test]
    fn clone_budget_rejection_continues_with_zero_cost_tag() {
        let target_type = "T".repeat(33 * 1024 * 1024);
        let mut first = element(&ID_TARGETS, &element(&ID_TARGET_TYPE, target_type.as_bytes()));
        first.extend_from_slice(&simple_tag("K", "v0"));
        first.extend_from_slice(&simple_tag("K", "v1"));
        let second = simple_tag("", "zero");
        let segment = tags(&[tag(&first), tag(&second)].concat());
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["v0", "zero"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn clone_budget_is_shared_across_tags_elements() {
        let target_type = "T".repeat(8 * 1024 * 1024);
        let build_tags = || {
            let mut payload =
                element(&ID_TARGETS, &element(&ID_TARGET_TYPE, target_type.as_bytes()));
            for index in 0..10 {
                payload.extend_from_slice(&simple_tag("K", &format!("v{index}")));
            }
            tags(&tag(&payload))
        };
        let segment = [build_tags(), build_tags()].concat();
        let scan = scan(&webm(&segment)).expect("matroska");
        // ファイル全体で 64 MiB の予算を共有するため 7 件で打ち切る。
        assert_eq!(scan.records.len(), 7);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn tag_count_exactly_completes() {
        let mut tag_payload = Vec::new();
        for index in 0..4096 {
            tag_payload.extend_from_slice(&simple_tag(
                &format!("KEY{index}"),
                &format!("v{index}"),
            ));
        }
        let segment = tags(&tag(&tag_payload));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn record_total_limit_exactly_completes() {
        let mut segment = Vec::new();
        for block in 0..4 {
            let mut tag_payload = Vec::new();
            for index in 0..4096 {
                tag_payload.extend_from_slice(&simple_tag(
                    "K",
                    &format!("v{}", block * 4096 + index),
                ));
            }
            segment.extend_from_slice(&tags(&tag(&tag_payload)));
        }
        let scan = scan(&webm(&segment)).expect("matroska");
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
    fn an_element_walk_that_reaches_the_step_limit_stops_as_incomplete() {
        // 2 バイトの Void 要素を歩数上限より多く並べる。
        let elements = MAX_ELEMENT_STEPS + 1;
        let mut segment = Vec::with_capacity(elements * 2);
        for _ in 0..elements {
            segment.extend_from_slice(&[0xEC, 0x80]);
        }
        let file = webm(&segment);
        let scan = scan(&file).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn record_total_limit_is_reported_incomplete() {
        // 1 ブロック 4096 件の Tags を 5 つ並べ、ファイル全体の上限 16384 件で打ち切る。
        let mut segment = Vec::new();
        for block in 0..5 {
            let mut tag_payload = Vec::new();
            for index in 0..4096 {
                tag_payload.extend_from_slice(&simple_tag(
                    "K",
                    &format!("v{}", block * 4096 + index),
                ));
            }
            segment.extend_from_slice(&tags(&tag(&tag_payload)));
        }
        let scan = scan(&webm(&segment)).expect("matroska");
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

    fn nested_simple_tag(depth: usize) -> Vec<u8> {
        let mut payload = element(&ID_TAG_NAME, b"NAME");
        payload.extend_from_slice(&element(&ID_TAG_STRING, b"value"));
        let mut nested = element(&ID_SIMPLE_TAG, &payload);
        for _ in 1..depth {
            nested = element(&ID_SIMPLE_TAG, &nested);
        }
        nested
    }

    #[test]
    fn simple_tag_nesting_at_the_depth_limit_is_read() {
        // Tag 直下の SimpleTag を 1 段目として 16 段までは読める。
        let segment = tags(&tag(&nested_simple_tag(16)));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert_eq!(bodies(&scan), ["value"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn simple_tag_nesting_over_the_depth_limit_is_reported_incomplete() {
        // 17 段目は深さ上限 16 を超えるため、その枝を打ち切って未完を立てる。
        let segment = tags(&tag(&nested_simple_tag(17)));
        let scan = scan(&webm(&segment)).expect("matroska");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn fallback_candidate_limit_is_respected() {
        // Tags のバイト走査候補は最大 16 件。不正な候補が 16 件先にあると本物の
        // Tags には届かない。
        let real = tags(&tag(&simple_tag("PROMPT", "kept")));
        let mut decoy = super::TAGS_ID_BYTES.to_vec();
        decoy.extend_from_slice(&vint(usize::MAX / 2, None));
        let build = |decoys: usize| {
            let mut cluster_payload = ID_CLUSTER.to_vec();
            cluster_payload.extend_from_slice(&vint(usize::MAX / 2, None));
            for _ in 0..decoys {
                cluster_payload.extend_from_slice(&decoy);
            }
            cluster_payload.extend_from_slice(&real);
            let segment = unknown_size_element(&ID_CLUSTER, &cluster_payload);
            let mut file = ebml_header("webm");
            file.extend_from_slice(&element(&ID_SEGMENT, &segment));
            file
        };

        let exhausted = scan(&build(16)).expect("matroska");
        assert!(exhausted.records.is_empty());
        assert_eq!(
            exhausted.incomplete,
            Some(ScanIncompleteReason::FallbackNotFound)
        );

        let adopted = scan(&build(15)).expect("matroska");
        assert_eq!(bodies(&adopted), ["kept"]);
        assert_eq!(
            adopted.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(
            adopted.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn truncated_inputs_never_panic() {
        let mut segment = info("a movie");
        segment.extend_from_slice(&tags(&tag(&[
            simple_tag("PROMPT", "a cat"),
            simple_tag("WORKFLOW", "{}"),
        ]
        .concat())));
        segment.extend_from_slice(&unknown_size_element(
            &ID_CLUSTER,
            &element(&ID_SIMPLE_BLOCK, &[0x81, 1, 2]),
        ));
        let file = webm(&segment);
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let _ = scan(&garbage);
        let mut header_only = ebml_header("webm");
        header_only.extend_from_slice(&garbage);
        let _ = scan(&header_only);
    }
}
