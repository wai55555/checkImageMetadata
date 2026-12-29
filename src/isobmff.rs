//! ISOBMFF（MP4 / MOV / M4A）の atom ウォークとメタデータ抽出（仕様書 §6.4.1）。
//!
//! 主経路は atom ヘッダだけを辿り、`mdat` 本体には触れない。`meta` atom の3形式
//! （mdta `keys`/`ilst`、`ilst` 直下の ©xxx、freeform）と、`meta` の外にある
//! 旧式 `udta` の国際テキスト、XMP の2経路（`udta/XMP_` と XMP 用 uuid atom）を読む。
//! トップレベルウォークが `moov` に到達する前に壊れた場合は `moov` シグネチャの
//! 探索へフォールバックし、得たレコードに [`record::AV_FALLBACK_UNPROVEN`] を付ける。

use std::borrow::Cow;

use crate::av_keys;
use crate::extract::{Format, ScanIncompleteReason};
use crate::record::{self, sanitized_len_and_changed, CloneBudget, DetailTokens, RecordView, Source};
use crate::shift_jis;
use crate::xmp;

/// メタデータブロック1個の上限（`ilst` 全体）。§6.4.0。
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
const MAX_TAGS_PER_BLOCK: usize = 4096;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;
/// 入れ子の深さ上限。§6.4.0。
const MAX_DEPTH: usize = 16;
/// ヘッダ辿りの歩数上限。§6.4.0。
const MAX_ATOM_STEPS: usize = 1_000_000;
/// フォールバックの候補試行上限。§6.4.0。
const MAX_FALLBACK_CANDIDATES: usize = 16;

/// ISO-BMFF 用 XMP uuid atom の usertype（Adobe XMP Specification Part 3）。
/// ExifTool が MP4 の XMP として扱う uuid（QuickTime.pm の `uuid` 条件）と同じ値で、
/// フィクスチャでもこの値を固定して使う（仕様書 §10 R-1）。
pub const XMP_UUID: [u8; 16] = [
    0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC,
];

const CONTAINER_TYPES: [&[u8; 4]; 6] = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"];

/// ISOBMFF の走査結果。
pub struct IsobmffScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// トップレベルに現れる代表的な atom 種別。`ftyp` を持たない古典的な
/// QuickTime ファイルを見分けるために使う。
const TOP_LEVEL_KINDS: [&[u8; 4]; 9] = [
    b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot", b"uuid", b"junk", b"meta",
];

/// マジックバイトから ISOBMFF かどうかと `format` の報告値を決める。
///
/// `ftyp` があれば major brand で `M4A` / `M4B` / `M4P` 系を `M4a`、`qt  ` を `Mov`、
/// それ以外を `Mp4` とする（区別し過ぎず、同一ウォークで処理する）。
/// `ftyp` は QuickTime では任意のため、無い場合もトップレベル atom 列として
/// 読めるなら対象にする。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        let size = u32::from_be_bytes(bytes[0..4].try_into().ok()?);
        if size != 0 && size != 1 && size < 8 {
            return None;
        }
        let brand_offset: usize = if size == 1 { 16 } else { 8 };
        match bytes.get(brand_offset..brand_offset.checked_add(4)?)? {
            b"M4A " | b"M4B " | b"M4P " => return Some(Format::M4a),
            b"qt  " => return Some(Format::Mov),
            _ => return Some(Format::Mp4),
        }
    }
    // `ftyp` 無し。先頭が妥当なトップレベル atom なら ISOBMFF として扱う。
    // 形式名は brand で決められないため、古典的な QuickTime（MOV）として報告する。
    looks_like_atom_stream(bytes).then_some(Format::Mov)
}

/// 先頭が妥当なトップレベル atom ヘッダか。
fn looks_like_atom_stream(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(0..8) else {
        return false;
    };
    let size = u32::from_be_bytes(header[0..4].try_into().expect("4 bytes"));
    let kind: [u8; 4] = header[4..8].try_into().expect("4 bytes");
    if !kind.iter().all(|byte| byte.is_ascii_graphic()) {
        return false;
    }
    if !TOP_LEVEL_KINDS.contains(&&kind) {
        return false;
    }
    match size {
        0 => true,
        1 => bytes
            .get(8..16)
            .map(|large| u64::from_be_bytes(large.try_into().expect("8 bytes")) >= 16)
            .unwrap_or(false),
        size => {
            let size = size as usize;
            size >= 8 && size <= bytes.len()
        }
    }
}

/// ISOBMFF を走査する。ISOBMFF でなければ None。
pub fn scan(bytes: &[u8]) -> Option<IsobmffScan> {
    let format = detect(bytes)?;
    let mut walker = Walker::new(bytes);
    let mut cursor = 0usize;
    let mut saw_moov = false;
    let mut top_broken = false;
    while cursor < bytes.len() {
        if walker.steps >= MAX_ATOM_STEPS {
            walker.mark(ScanIncompleteReason::LimitReached);
            top_broken = true;
            break;
        }
        walker.steps += 1;
        let Some(atom) = read_atom(bytes, cursor, bytes.len(), true) else {
            top_broken = true;
            break;
        };
        match &atom.kind {
            b"moov" => {
                saw_moov = true;
                walker.walk(atom.start + atom.header_len, atom.end, 0);
            }
            b"meta" => walker.handle_meta(&atom, 0),
            b"udta" => walker.handle_udta(&atom),
            b"uuid" => walker.handle_uuid(&atom),
            _ => {}
        }
        if atom.end <= cursor {
            top_broken = true;
            break;
        }
        cursor = atom.end;
    }
    if !saw_moov && top_broken {
        walker.search_moov_fallback();
    }
    Some(IsobmffScan {
        format,
        records: walker.records,
        incomplete: walker.incomplete,
    })
}

/// 1つの atom。`payload` はヘッダを除いた本体。
struct Atom<'a> {
    kind: [u8; 4],
    start: usize,
    header_len: usize,
    end: usize,
    payload: &'a [u8],
    /// 入れ子でサイズ 0（仕様外の復旧扱い）だったか。
    size_zero: bool,
}

impl Atom<'_> {
    fn len(&self) -> usize {
        self.end - self.start
    }
}

/// atom ヘッダを読む。`parent_end` は親の終端（トップレベルならファイル長）。
///
/// サイズ 0 はトップレベルでのみ「ファイル末尾まで」、入れ子では親の終端までとみなす
/// 復旧扱い。1 は 64-bit largesize。checked arithmetic で親範囲を超える子は打ち切る。
fn read_atom(bytes: &[u8], offset: usize, parent_end: usize, top_level: bool) -> Option<Atom<'_>> {
    let header_end = offset.checked_add(8)?;
    if header_end > parent_end {
        return None;
    }
    let size = u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
    let kind: [u8; 4] = bytes.get(offset + 4..offset + 8)?.try_into().ok()?;
    let (header_len, end, size_zero) = match size {
        0 => {
            // 入れ子での 0 は仕様外。親の終端までとして復旧する。
            (8usize, parent_end, !top_level)
        }
        1 => {
            let large_end = offset.checked_add(16)?;
            if large_end > parent_end {
                return None;
            }
            let large = u64::from_be_bytes(bytes.get(offset + 8..large_end)?.try_into().ok()?);
            let end = offset.checked_add(usize::try_from(large).ok()?)?;
            (16usize, end, false)
        }
        other => {
            let length = other as usize;
            if length < 8 {
                return None;
            }
            (8usize, offset.checked_add(length)?, false)
        }
    };
    if end > parent_end || end < offset.checked_add(header_len)? {
        return None;
    }
    let payload = bytes.get(offset + header_len..end)?;
    Some(Atom {
        kind,
        start: offset,
        header_len,
        end,
        payload,
        size_zero,
    })
}

/// freeform の `mean` と、そのサニタイズ後長（項ごとに 1 回だけ計算する）。
#[derive(Clone, Copy)]
struct MeanInfo {
    sanitized_len: usize,
    changed: bool,
    present: bool,
}

impl MeanInfo {
    fn new(value: &str) -> Self {
        let (sanitized_len, changed) = sanitized_len_and_changed(value);
        Self {
            sanitized_len,
            changed,
            present: !value.is_empty(),
        }
    }
}

/// `push_decoded_value` がレコードごとに複製する detail トークンの総バイト数
/// （区切りの `;` と `sanitized` トークンを含む）。値の復号と mean の再走査は行わない。
fn detail_token_cost(data: &DataValue, mean: Option<MeanInfo>) -> usize {
    let mut token_count = 0usize;
    let mut sum = 0usize;
    let mut sanitized = false;
    if mean.is_some() {
        token_count += 1;
        sum += "origin=freeform".len();
    }
    if let Some(mean) = mean {
        if mean.present {
            token_count += 1;
            sum += "namespace=".len() + mean.sanitized_len;
            sanitized |= mean.changed;
        }
    }
    if data.country != 0 || data.language != 0 {
        token_count += 2;
        sum += format!("country={}", data.country).len();
        sum += format!("language={}", data.language).len();
    }
    if !matches!(data.data_type, 0..=3) {
        token_count += 2;
        sum += format!("data-type={}", data.data_type).len();
        sum += format!("bytes={}", data.value.len()).len();
    }
    if sanitized {
        token_count += 1;
        sum += "sanitized".len();
    }
    sum.saturating_add(token_count.saturating_sub(1))
}

#[derive(Clone, Copy)]
enum ItemKey {
    Mdta(usize),
    Named([u8; 4]),
}

#[derive(Clone)]
enum KeyLabel {
    Static(&'static str),
    Range(std::ops::Range<usize>),
}

/// mdta `keys` 項ごとに 1 回だけ計算した正規化結果（ラベルとキーワードの範囲）。
#[derive(Clone)]
struct KeyNormalized {
    label: KeyLabel,
    keyword: std::ops::Range<usize>,
}

fn slice_range(container: &str, part: &str) -> std::ops::Range<usize> {
    let container_start = container.as_ptr() as usize;
    let container_end = container_start + container.len();
    let part_start = part.as_ptr() as usize;
    // 前提: part は container の部分文字列（現在の av_keys の全分岐で成立する）。
    debug_assert!(part_start >= container_start && part_start + part.len() <= container_end);
    let start = part_start - container_start;
    let end = start + part.len();
    debug_assert!(container.is_char_boundary(start) && container.is_char_boundary(end));
    start..end
}

struct Walker<'a> {
    bytes: &'a [u8],
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    steps: usize,
    /// 復旧・フォールバック経路を通ったか（以後のレコードに印を付ける）。
    unproven: bool,
    /// mdta `keys` の名前（1始まりの項番で引く）。
    keys: Vec<String>,
    /// `keys` 各項の正規化済みラベル・キーワード（項ごとに 1 回だけ計算）。
    keys_normalized: Vec<KeyNormalized>,
    /// ブロック単位（ilst / 旧式 udta テキスト）のレコード数上限を有効にするか。
    block_active: bool,
    /// 現在のブロックで発行したレコード数。
    block_records: usize,
    /// meta 内で共有するレコード複製（label/keyword/detail トークン）の予算。
    meta_clone_budget: CloneBudget,
}

impl<'a> Walker<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            records: Vec::new(),
            incomplete: None,
            steps: 0,
            unproven: false,
            keys: Vec::new(),
            keys_normalized: Vec::new(),
            block_active: false,
            block_records: 0,
            meta_clone_budget: CloneBudget::new(),
        }
    }

    fn mark(&mut self, reason: ScanIncompleteReason) {
        self.incomplete = crate::extract::merge_incomplete(self.incomplete, Some(reason));
    }

    fn push_record(&mut self, mut record: RecordView<'static>) {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        if self.block_active {
            // ブロックあたりのタグ件数上限はレコード単位（項・エントリ単位ではない）。
            // 追加が上限を超える時点で打ち切り、ちょうど上限で追加が無ければ完了。
            if self.block_records >= MAX_TAGS_PER_BLOCK {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.block_records += 1;
        }
        if self.unproven {
            record.detail = Some(match record.detail {
                Some(detail) => Cow::Owned(format!("{};{}", record::AV_FALLBACK_UNPROVEN, detail)),
                None => Cow::Borrowed(record::AV_FALLBACK_UNPROVEN),
            });
        }
        self.records.push(record);
    }

    /// 子 atom を読み、入れ子サイズ0（仕様外の復旧扱い）なら印と未完を立てる。
    fn read_child(&mut self, offset: usize, parent_end: usize) -> Option<Atom<'a>> {
        let atom = read_atom(self.bytes, offset, parent_end, false)?;
        if atom.size_zero {
            // 以降のレコードは素性が弱い印を付ける。
            self.unproven = true;
            self.mark(ScanIncompleteReason::StructureUnresolved);
        }
        Some(atom)
    }

    /// コンテナとして潜る atom を歩く。復旧印はこの階層の外へ持ち越さない。
    fn walk(&mut self, start: usize, end: usize, depth: usize) {
        let saved_unproven = self.unproven;
        self.walk_inner(start, end, depth);
        self.unproven = saved_unproven;
    }

    fn walk_inner(&mut self, start: usize, end: usize, depth: usize) {
        if depth > MAX_DEPTH {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let mut cursor = start;
        while cursor < end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(atom) = self.read_child(cursor, end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if CONTAINER_TYPES.contains(&&atom.kind) {
                self.walk(atom.start + atom.header_len, atom.end, depth + 1);
            } else {
                match &atom.kind {
                    b"udta" => self.handle_udta(&atom),
                    b"meta" => self.handle_meta(&atom, depth + 1),
                    b"uuid" => self.handle_uuid(&atom),
                    _ => {}
                }
            }
            if atom.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = atom.end;
        }
    }

    /// `udta` 直下。旧式 ©xxx テキスト、`meta`、`XMP_`、XMP uuid を読む。
    fn handle_udta(&mut self, atom: &Atom<'a>) {
        let saved_unproven = self.unproven;
        self.handle_udta_inner(atom);
        self.unproven = saved_unproven;
    }

    fn handle_udta_inner(&mut self, atom: &Atom<'a>) {
        let mut cursor = atom.start + atom.header_len;
        while cursor < atom.end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(child) = self.read_child(cursor, atom.end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            match &child.kind {
                b"meta" => self.handle_meta(&child, 0),
                b"XMP_" => self.handle_xmp(child.payload),
                b"uuid" => self.handle_uuid(&child),
                _ if child.kind[0] == 0xA9 => self.handle_legacy_text(&child),
                _ => {}
            }
            if child.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = child.end;
        }
    }

    /// `meta` atom の中身。ISO 形式（version/flags あり）と QuickTime 形式
    /// （version/flags なし）を `hdlr` の位置で判別する。
    ///
    /// mdta の `keys` は `meta` 単位のスコープなので、外側の `keys` は退避して
    /// この `meta` の解析が終わったら戻す。復旧印も同様に持ち越さない。
    fn handle_meta(&mut self, atom: &Atom<'a>, depth: usize) {
        let saved_keys = std::mem::take(&mut self.keys);
        let saved_keys_normalized = std::mem::take(&mut self.keys_normalized);
        let saved_unproven = self.unproven;
        let saved_clone_budget = self.meta_clone_budget;
        self.meta_clone_budget = CloneBudget::new();
        self.handle_meta_inner(atom, depth);
        self.meta_clone_budget = saved_clone_budget;
        self.unproven = saved_unproven;
        self.keys = saved_keys;
        self.keys_normalized = saved_keys_normalized;
    }

    fn handle_meta_inner(&mut self, atom: &Atom<'a>, depth: usize) {
        if atom.len() > MAX_BLOCK_BYTES {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        if depth > MAX_DEPTH {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let payload_start = atom.start + atom.header_len;
        let children_start = if is_hdlr(self.bytes, payload_start, atom.end) {
            // QuickTime 形式。version/flags が無い。
            payload_start
        } else if is_hdlr(self.bytes, payload_start + 4, atom.end) {
            // ISO 形式。先頭4バイトの version/flags を飛ばす。
            payload_start + 4
        } else {
            self.mark(ScanIncompleteReason::StructureUnresolved);
            return;
        };

        // `keys` を先に読み、`ilst` の項番からキー名を引けるようにする。
        let mut cursor = children_start;
        while cursor < atom.end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(child) = self.read_child(cursor, atom.end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if &child.kind == b"keys" {
                self.parse_keys(&child);
            }
            if child.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = child.end;
        }

        let mut cursor = children_start;
        while cursor < atom.end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(child) = self.read_child(cursor, atom.end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if &child.kind == b"ilst" {
                self.handle_ilst(&child);
            }
            if child.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = child.end;
        }
    }

    /// mdta の `keys` atom。version/flags 4バイト＋エントリ数 u32、各エントリは
    /// 「サイズ＋名前空間4バイト＋名前」。
    fn parse_keys(&mut self, atom: &Atom<'a>) {
        let payload = atom.payload;
        let Some(count_bytes) = payload.get(4..8) else {
            self.mark(ScanIncompleteReason::StructureUnresolved);
            return;
        };
        let count = u32::from_be_bytes(count_bytes.try_into().expect("4 bytes were checked"));
        let mut cursor = 8usize;
        for _ in 0..count {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            // 件数上限の判定より先にエントリのサイズと境界を検証する。
            let Some(size_bytes) = payload.get(cursor..cursor.saturating_add(4)) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            let size = u32::from_be_bytes(size_bytes.try_into().expect("4 bytes were checked")) as usize;
            if size < 8 {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            let Some(entry) = payload.get(cursor..cursor.saturating_add(size)) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            if self.keys.len() >= MAX_TAGS_PER_BLOCK {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            // 先頭4バイトはサイズ、続く4バイトは名前空間（mdta 等）、残りが名前。
            let name = String::from_utf8_lossy(&entry[8..]).into_owned();
            let normalized = av_keys::normalize_mdta_name(&name);
            let (label, keyword) = av_keys::label_and_keyword(normalized);
            let label = if let Some(entry) = av_keys::lookup(normalized.key) {
                KeyLabel::Static(entry.label)
            } else {
                KeyLabel::Range(slice_range(&name, label))
            };
            self.keys_normalized.push(KeyNormalized {
                label,
                keyword: slice_range(&name, keyword),
            });
            self.keys.push(name);
            cursor += size;
        }
    }

    /// `ilst` atom。項（アイテム）ごとに `data` atom を読む。
    fn handle_ilst(&mut self, atom: &Atom<'a>) {
        let saved_unproven = self.unproven;
        let saved_block_active = self.block_active;
        let saved_block_records = self.block_records;
        self.block_active = true;
        self.block_records = 0;
        self.handle_ilst_inner(atom);
        self.block_active = saved_block_active;
        self.block_records = saved_block_records;
        self.unproven = saved_unproven;
    }

    fn handle_ilst_inner(&mut self, atom: &Atom<'a>) {
        if atom.len() > MAX_BLOCK_BYTES {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let mut cursor = atom.start + atom.header_len;
        while cursor < atom.end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(item) = self.read_child(cursor, atom.end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            self.handle_ilst_item(&item);
            if item.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = item.end;
        }
    }

    /// `ilst` の1項。mdta 項番、©xxx、freeform、その他の4文字キーを受ける。
    fn handle_ilst_item(&mut self, item: &Atom<'a>) {
        let saved_unproven = self.unproven;
        self.handle_ilst_item_inner(item);
        self.unproven = saved_unproven;
    }

    fn handle_ilst_item_inner(&mut self, item: &Atom<'a>) {
        let mut datas: Vec<DataValue> = Vec::new();
        // 発行レコード基準の上限。この項で保持する data 候補も残り枠 + 1 件に
        // 抑える（上限判定そのものは emit 時の push_record が行う）。
        let max_datas = MAX_TAGS_PER_BLOCK - self.block_records + 1;
        let mut mean: Option<String> = None;
        let mut name: Option<String> = None;
        let mut cursor = item.start + item.header_len;
        while cursor < item.end {
            if self.steps >= MAX_ATOM_STEPS {
                self.mark(ScanIncompleteReason::LimitReached);
                return;
            }
            self.steps += 1;
            let Some(child) = self.read_child(cursor, item.end) else {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            };
            match &child.kind {
                b"data" => {
                    if child.payload.len() < 8 {
                        self.mark(ScanIncompleteReason::StructureUnresolved);
                    } else if datas.len() < max_datas {
                        if let Some(value) = parse_data(child.payload) {
                            datas.push(value);
                        }
                    }
                    // 上限超過分の data は値のコピーを行わない（ヘッダ検証のみ）。
                }
                b"mean" => mean = decode_fullbox_text(child.payload),
                b"name" => name = decode_fullbox_text(child.payload),
                _ => {}
            }
            if child.end <= cursor {
                self.mark(ScanIncompleteReason::StructureUnresolved);
                return;
            }
            cursor = child.end;
        }

        if &item.kind == b"----" {
            if !self.emit_freeform(mean.as_deref(), name.as_deref(), &datas) && !datas.is_empty() {
                // キーを持たない freeform 項の data は読めていない。
                self.mark(ScanIncompleteReason::StructureUnresolved);
            }
            return;
        }
        if datas.is_empty() {
            // data を持たない項はレコードを作らない（キー解決も複製もしない）。
            return;
        }

        let Some(item_key) = self.resolve_item_key(&item.kind) else {
            // キーを解決できない項の data は落とすため、未完として報告する。
            self.mark(ScanIncompleteReason::StructureUnresolved);
            return;
        };
        for data in &datas {
            self.emit_value(item_key, data);
        }
    }

    /// `ilst` の項の種類からキーを決める。mdta の項番は `keys` の名前で引く
    /// （キー全長のコピーはせず、必要になった時点で参照する）。
    fn resolve_item_key(&self, kind: &[u8; 4]) -> Option<ItemKey> {
        if !self.keys.is_empty() {
            // mdta の項番は 4 バイトのビッグエンディアン整数（1始まり）。
            let index = u32::from_be_bytes(*kind) as usize;
            if index >= 1 && index <= self.keys.len() {
                return Some(ItemKey::Mdta(index - 1));
            }
        }
        if kind[0] == 0xA9 || kind.iter().all(|byte| byte.is_ascii_graphic()) {
            return Some(ItemKey::Named(*kind));
        }
        None
    }

    /// 項目キーのラベルとキーワードを返す。mdta は `keys` 項ごとにキャッシュした
    /// 正規化結果を借用し、4文字キーだけ短い文字列を組み立てる。
    fn item_label_keyword(&self, key: ItemKey) -> (Cow<'_, str>, Cow<'_, str>) {
        match key {
            ItemKey::Mdta(index) => {
                let name = &self.keys[index];
                let normalized = &self.keys_normalized[index];
                let label = match &normalized.label {
                    KeyLabel::Static(label) => Cow::Borrowed(*label),
                    KeyLabel::Range(range) => Cow::Borrowed(&name[range.clone()]),
                };
                let keyword = Cow::Borrowed(&name[normalized.keyword.clone()]);
                (label, keyword)
            }
            ItemKey::Named(kind) => {
                let name = kind_to_key(&kind);
                let normalized = av_keys::normalize_mdta_name(&name);
                let (label, keyword) = av_keys::label_and_keyword(normalized);
                (Cow::Owned(label.to_owned()), Cow::Owned(keyword.to_owned()))
            }
        }
    }

    /// freeform 項（`----`）。`mean`（名前空間）／`name`（キー名）／`data`。
    ///
    /// キーを決められず1件もレコード化しなかった場合は false を返す。
    fn emit_freeform(&mut self, mean: Option<&str>, name: Option<&str>, datas: &[DataValue]) -> bool {
        let key_name = match (name, mean) {
            (Some(name), _) if !name.is_empty() => name,
            (_, Some(mean)) if !mean.is_empty() => mean,
            _ => return false,
        };
        // 正規化とサニタイズ後長は候補ごとに繰り返さず、この項で 1 回だけ計算する。
        let normalized = av_keys::normalize_mdta_name(key_name);
        let (label, keyword) = av_keys::label_and_keyword(normalized);
        let mean_info = mean.map(MeanInfo::new);
        for data in datas {
            self.emit_value_precomputed(label, keyword, data, mean, mean_info);
        }
        true
    }

    /// 1つの `data` atom を1レコードにする。同じ項に複数の `data` があれば
    /// 呼び出し側が項ごとに複数レコードを作る（§6.4.1）。
    fn emit_value(&mut self, key: ItemKey, data: &DataValue) {
        debug_assert!(self.block_active, "emit_value is only called inside handle_ilst");
        // 不変条件: handle_ilst の block_active=true 内からのみ呼ばれる。件数上限の
        // 判定は block_active に依存せず常に実行する（block_records の増分は
        // push_record の block_active 条件内なので、経路保証は debug_assert で確認）。
        if self.block_records >= MAX_TAGS_PER_BLOCK {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let detail_cost = detail_token_cost(data, None);
        let cost = {
            let (label, keyword) = self.item_label_keyword(key);
            label
                .len()
                .saturating_add(keyword.len())
                .saturating_add(detail_cost)
        };
        if !self.try_charge_clone(cost, detail_cost) {
            return;
        }
        let (label, keyword) = {
            let (label, keyword) = self.item_label_keyword(key);
            (label.into_owned(), keyword.into_owned())
        };
        self.push_decoded_value(label, keyword, data, None);
    }

    fn emit_value_precomputed(
        &mut self,
        label: &str,
        keyword: &str,
        data: &DataValue,
        freetext_mean: Option<&str>,
        mean_info: Option<MeanInfo>,
    ) {
        debug_assert!(
            self.block_active,
            "emit_value_precomputed is only called inside handle_ilst"
        );
        debug_assert!(
            self.block_active,
            "emit_value_precomputed is only called inside handle_ilst"
        );
        // 不変条件: handle_ilst の block_active=true 内からのみ呼ばれる。件数上限の
        // 判定は block_active に依存せず常に実行する（block_records の増分は
        // push_record の block_active 条件内なので、経路保証は debug_assert で確認）。
        if self.block_records >= MAX_TAGS_PER_BLOCK {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let detail_cost = detail_token_cost(data, mean_info);
        let cost = label
            .len()
            .saturating_add(keyword.len())
            .saturating_add(detail_cost);
        if !self.try_charge_clone(cost, detail_cost) {
            return;
        }
        self.push_decoded_value(label.to_owned(), keyword.to_owned(), data, freetext_mean);
    }

    fn try_charge_clone(&mut self, base_cost: usize, detail_cost: usize) -> bool {
        let cost = if self.unproven {
            base_cost.saturating_add(if detail_cost > 0 {
                record::AV_FALLBACK_UNPROVEN.len() + 1
            } else {
                record::AV_FALLBACK_UNPROVEN.len()
            })
        } else {
            base_cost
        };
        if self.meta_clone_budget.try_charge(cost) {
            true
        } else {
            self.mark(ScanIncompleteReason::LimitReached);
            false
        }
    }

    fn push_decoded_value(
        &mut self,
        label: String,
        keyword: String,
        data: &DataValue,
        freetext_mean: Option<&str>,
    ) {
        let mut tokens = DetailTokens::new();
        if freetext_mean.is_some() {
            tokens.push_token("origin=freeform");
        }
        if let Some(mean) = freetext_mean {
            if !mean.is_empty() {
                tokens.push_value("namespace", mean);
            }
        }
        if data.country != 0 || data.language != 0 {
            tokens.push_number("country", u64::from(data.country));
            tokens.push_number("language", u64::from(data.language));
        }
        let body = match decode_value(data.data_type, &data.value) {
            Some(text) => text,
            None => {
                // バイナリ値は本文を載せず、存在＋バイト長を detail に入れる。
                tokens.push_number("data-type", u64::from(data.data_type));
                tokens.push_number("bytes", data.value.len() as u64);
                String::new()
            }
        };
        self.push_record(RecordView {
            source: Source::Mp4Meta,
            label: Cow::Owned(label),
            body: Cow::Owned(body),
            keyword: Some(Cow::Owned(keyword)),
            detail: tokens.finish(),
        });
    }

    /// `meta` の外、`udta` 直下の旧式 ©xxx テキスト（QTFF User Data Text）。
    fn handle_legacy_text(&mut self, atom: &Atom<'a>) {
        let key = kind_to_key(&atom.kind);
        let payload = atom.payload;
        if payload.is_empty() {
            return;
        }
        if payload.len() > MAX_BLOCK_BYTES {
            // ブロック上限。このブロックをスキップして他のブロックは続行する。
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        let saved_block_active = self.block_active;
        let saved_block_records = self.block_records;
        self.block_active = true;
        self.block_records = 0;
        self.emit_legacy_entries(&key, payload);
        self.block_active = saved_block_active;
        self.block_records = saved_block_records;
    }

    fn emit_legacy_entries(&mut self, key: &str, payload: &[u8]) {
        // 仕様どおりサイズが4バイトヘッダを含む形を先に試し、実在の書き手の多数派で
        // ある「サイズ＝テキスト長」の形へフォールバックする。両方が解析できる場合は、
        // 仕様形だけが空エントリ（ヌルパディング）を挟むときは「サイズ＝テキスト長」を
        // 採る（テキスト末尾が `00 04 .. ..` のときに仕様形が誤って通るため）。
        let max_records = MAX_TAGS_PER_BLOCK + 1;
        let spec_form = parse_user_data_entries(payload, true, max_records);
        let length_form = parse_user_data_entries(payload, false, max_records);
        let entries = select_user_data_entries(spec_form, length_form);
        if let Some((entries, truncated)) = entries {
            for (language, text) in entries {
                if text.is_empty() {
                    continue;
                }
                self.emit_legacy_entry(key, language, text);
            }
            if truncated {
                // 生成を打ち切った分があるため上限打ち切りとして未完を立てる。
                self.mark(ScanIncompleteReason::LimitReached);
            }
            return;
        }
        // 構造として解析できない場合のみヒューリスティクス復号へ落とす。
        let mut tokens = DetailTokens::new();
        tokens.push_token("decoding=heuristic");
        let body = heuristic_decode(payload);
        self.push_legacy_record(key, body, tokens);
    }

    /// 旧式テキストの1エントリ。言語コードで復号方式を決める。
    fn emit_legacy_entry(&mut self, key: &str, language: u16, text: &[u8]) {
        let mut tokens = DetailTokens::new();
        let body = decode_user_data_text(language, text, &mut tokens);
        self.push_legacy_record(key, body, tokens);
    }

    fn push_legacy_record(&mut self, key: &str, body: String, tokens: DetailTokens) {
        let normalized = av_keys::normalize_mdta_name(key);
        let (label, keyword) = av_keys::label_and_keyword(normalized);
        self.push_record(RecordView {
            source: Source::Mp4Legacy,
            label: Cow::Owned(label.to_owned()),
            body: Cow::Owned(body),
            keyword: Some(Cow::Owned(keyword.to_owned())),
            detail: tokens.finish(),
        });
    }

    /// XMP の uuid atom。usertype が XMP 用のときだけ既存 `xmp.rs` へ渡す。
    fn handle_uuid(&mut self, atom: &Atom<'a>) {
        if let Some(usertype) = atom.payload.get(..16) {
            if usertype == XMP_UUID {
                self.handle_xmp(&atom.payload[16..]);
            }
        }
    }

    fn handle_xmp(&mut self, packet: &[u8]) {
        for record in xmp::parse(packet, Source::Mp4Xmp) {
            self.push_record(own_record(&record));
        }
    }

    /// トップレベルウォークが moov に到達する前に壊れた場合のフォールバック。
    /// `moov` シグネチャの出現位置を候補（最大16件）とし、宣言サイズと直下の子
    /// atom の整合が取れた最初の候補を採用する。得たレコードには unproven 印が付く。
    fn search_moov_fallback(&mut self) {
        let mut search_from = 0usize;
        let mut tried = 0usize;
        while tried < MAX_FALLBACK_CANDIDATES {
            let Some(relative) = find_bytes(&self.bytes[search_from..], b"moov") else {
                break;
            };
            let found = search_from + relative;
            search_from = found + 4;
            tried += 1;
            if found < 4 {
                continue;
            }
            let start = found - 4;
            let Some(atom) = read_atom(self.bytes, start, self.bytes.len(), true) else {
                continue;
            };
            if &atom.kind != b"moov" {
                continue;
            }
            if !children_are_consistent(
                self.bytes,
                atom.start + atom.header_len,
                atom.end,
                &mut self.steps,
            ) {
                if self.steps >= MAX_ATOM_STEPS {
                    // 検証歩数上限に達したら候補探索を打ち切り、上限打ち切りとする。
                    self.mark(ScanIncompleteReason::LimitReached);
                    return;
                }
                continue;
            }
            self.unproven = true;
            self.mark(ScanIncompleteReason::StructureUnresolved);
            self.walk(atom.start + atom.header_len, atom.end, 0);
            return;
        }
        self.mark(ScanIncompleteReason::FallbackNotFound);
    }
}

/// `data` atom の値（ロケールと type indicator を含む）。
struct DataValue {
    data_type: u32,
    country: u16,
    language: u16,
    value: Vec<u8>,
}

/// `data` atom の内部レイアウトを読む。
/// 「type indicator 4バイト（type set 1バイト＋type 3バイト）＋country 2バイト＋
/// language 2バイト」の後に値が始まる。
fn parse_data(payload: &[u8]) -> Option<DataValue> {
    let header = payload.get(..8)?;
    let data_type = u32::from_be_bytes(header[0..4].try_into().ok()?);
    let country = u16::from_be_bytes(header[4..6].try_into().ok()?);
    let language = u16::from_be_bytes(header[6..8].try_into().ok()?);
    Some(DataValue {
        data_type,
        country,
        language,
        value: payload[8..].to_vec(),
    })
}

/// `data` の値を復号する。本文として扱えない型（画像等）は None。
///
/// type indicator は 1（UTF-8）、2（UTF-16BE）、3（Shift-JIS）を本文として復号し、
/// 0 は UTF-8 として試す。それ以外は存在のみ。
fn decode_value(data_type: u32, value: &[u8]) -> Option<String> {
    match data_type {
        0 | 1 => Some(String::from_utf8_lossy(value).into_owned()),
        2 => Some(decode_utf16be(value)),
        3 => Some(shift_jis::decode(value)),
        _ => None,
    }
}

fn decode_utf16be(bytes: &[u8]) -> String {
    // 先頭の BOM は本文ではないため取り除く（旧式 udta 経路と同じ扱い）。
    let bytes = bytes.strip_prefix(&[0xFE, 0xFF]).unwrap_or(bytes);
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    let mut output = String::with_capacity(units.len());
    for character in char::decode_utf16(units) {
        output.push(character.unwrap_or('\u{FFFD}'));
    }
    if bytes.len() % 2 == 1 {
        output.push('\u{FFFD}');
    }
    output
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let mut output = String::with_capacity(units.len());
    for character in char::decode_utf16(units) {
        output.push(character.unwrap_or('\u{FFFD}'));
    }
    if bytes.len() % 2 == 1 {
        output.push('\u{FFFD}');
    }
    output
}

/// `mean` / `name` の FullBox テキスト（先頭4バイトの version/flags を飛ばす）。
fn decode_fullbox_text(payload: &[u8]) -> Option<String> {
    if payload.len() < 4 {
        return None;
    }
    Some(String::from_utf8_lossy(&payload[4..]).into_owned())
}

/// `parse_user_data_entries` の結果。`(空でないエントリ列, 空エントリを含むか, 上限で打ち切りか)`。
type ParsedUserData<'a> = (Vec<(u16, &'a [u8])>, bool, bool);

/// 仕様形と長さ形の解析結果から採用する形式を選ぶ。
///
/// 片方だけが打ち切られた場合は、打ち切られていない（最後まで検証できた）方を採る。
/// どちらも同じ打ち切り状態なら、仕様形が空エントリを含み長さ形が含まない場合だけ
/// 長さ形を採る（それ以外は仕様形を優先する）。
type SelectedUserData<'a> = (Vec<(u16, &'a [u8])>, bool);

fn select_user_data_entries<'a>(
    spec: Option<ParsedUserData<'a>>,
    length: Option<ParsedUserData<'a>>,
) -> Option<SelectedUserData<'a>> {
    match (spec, length) {
        (
            Some((spec_entries, spec_empty, spec_truncated)),
            Some((length_entries, length_empty, length_truncated)),
        ) => {
            let choose_length = if spec_truncated != length_truncated {
                !length_truncated
            } else {
                spec_empty && !length_empty
            };
            if choose_length {
                Some((length_entries, length_truncated))
            } else {
                Some((spec_entries, spec_truncated))
            }
        }
        (Some((entries, _, truncated)), None) => Some((entries, truncated)),
        (None, Some((entries, _, truncated))) => Some((entries, truncated)),
        (None, None) => None,
    }
}

/// 旧式テキスト（QTFF User Data Text）のエントリ列を読む。
///
/// `include_header` が true なら 16ビットサイズが4バイトヘッダを含む（仕様どおり）、
/// false ならサイズはテキスト長のみ（Apple や ffmpeg など実在の書き手の多数派）。
/// 末尾まで過不足なく解析できた場合だけ Some を返す。
fn parse_user_data_entries(
    payload: &[u8],
    include_header: bool,
    max_records: usize,
) -> Option<ParsedUserData<'_>> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    let mut any_empty = false;
    loop {
        if cursor >= payload.len() {
            return Some((entries, any_empty, false));
        }
        if entries.len() >= max_records {
            // 空でないエントリ（発行可能レコード）が上限に達した。残りの妥当性は
            // 検証せず打ち切る（ブロック上限で中止されるため）。
            return Some((entries, any_empty, true));
        }
        let header = payload.get(cursor..cursor.checked_add(4)?)?;
        let size = usize::from(u16::from_be_bytes([header[0], header[1]]));
        let language = u16::from_be_bytes([header[2], header[3]]);
        let text_len = if include_header {
            if size < 4 {
                return None;
            }
            size - 4
        } else {
            size
        };
        let text = payload.get(cursor + 4..(cursor + 4).checked_add(text_len)?)?;
        if text.is_empty() {
            // 形式選択の判定にだけ使う。記録候補には数えない。
            any_empty = true;
        } else {
            entries.push((language, text));
        }
        cursor += 4 + text_len;
    }
}

/// 旧式テキストの復号。言語コードで方式を決める。
///
/// Mac 言語コードの範囲（0x400 未満）と、未指定 Macintosh 言語の特殊値 0x7FFF は
/// Latin-1 による近似（`decoding=mac-approx`）、ISO 言語コードの範囲（0x400 以上）は
/// UTF-8（BOM があれば UTF-16）とする。
fn decode_user_data_text(language: u16, text: &[u8], tokens: &mut DetailTokens) -> String {
    if language < 0x400 || language == 0x7FFF {
        tokens.push_token("decoding=mac-approx");
        return latin1(text);
    }
    if let Some(rest) = text.strip_prefix(&[0xFE, 0xFF]) {
        tokens.push_token("decoding=utf-16be");
        return decode_utf16be(rest);
    }
    if let Some(rest) = text.strip_prefix(&[0xFF, 0xFE]) {
        tokens.push_token("decoding=utf-16le");
        return decode_utf16le(rest);
    }
    String::from_utf8_lossy(text).into_owned()
}

/// 構造解析に失敗した旧式テキストのヒューリスティクス復号。
/// UTF-16BE の特徴判定 → UTF-8 → Latin-1 の順に試す。
fn heuristic_decode(payload: &[u8]) -> String {
    if let Some(rest) = payload.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16be(rest);
    }
    if payload.len() >= 2 && payload.len() % 2 == 0 {
        let pairs = payload.len() / 2;
        let zero_high_bytes = payload
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|byte| **byte == 0)
            .count();
        if zero_high_bytes * 2 > pairs {
            return decode_utf16be(payload);
        }
    }
    match std::str::from_utf8(payload) {
        Ok(text) => text.to_owned(),
        Err(_) => latin1(payload),
    }
}

/// Latin-1（ISO-8859-1）として近似する。MacRoman の厳密変換はしない。
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

/// atom の種類（4バイト）をキー名にする。©xxx の 0xA9 は U+00A9 として扱う。
fn kind_to_key(kind: &[u8; 4]) -> String {
    if kind[0] == 0xA9 {
        let mut key = String::from('\u{a9}');
        key.push_str(&String::from_utf8_lossy(&kind[1..]));
        key
    } else {
        String::from_utf8_lossy(kind).into_owned()
    }
}

fn is_hdlr(bytes: &[u8], offset: usize, end: usize) -> bool {
    read_atom(bytes, offset, end, false)
        .map(|atom| &atom.kind == b"hdlr")
        .unwrap_or(false)
}

/// `moov` 候補の直下の子 atom がサイズ整合で並んでいるかを見る。
fn children_are_consistent(
    bytes: &[u8],
    start: usize,
    end: usize,
    steps: &mut usize,
) -> bool {
    let mut cursor = start;
    let mut count = 0usize;
    while cursor < end {
        // 検証歩数もファイル全体の atom 歩数予算に課金する。
        if *steps >= MAX_ATOM_STEPS {
            return false;
        }
        *steps += 1;
        let Some(atom) = read_atom(bytes, cursor, end, false) else {
            return false;
        };
        if atom.end <= cursor {
            return false;
        }
        if atom.size_zero {
            // 復旧扱いの子が混じる候補は、整合が取れているとは言わない。
            return false;
        }
        count += 1;
        cursor = atom.end;
    }
    count > 0 && cursor == end
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    memchr::memmem::find(haystack, needle)
}

/// XMP のレコード（mmap からの借用を含み得る）を所有化する。
fn own_record(record: &RecordView<'_>) -> RecordView<'static> {
    RecordView {
        source: record.source,
        label: Cow::Owned(record.label.to_string()),
        body: Cow::Owned(record.body.to_string()),
        keyword: record.keyword.as_ref().map(|value| Cow::Owned(value.to_string())),
        detail: record.detail.as_ref().map(|value| Cow::Owned(value.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::{detect, scan, IsobmffScan, MAX_ATOM_STEPS, MAX_BLOCK_BYTES, XMP_UUID};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::{Source, AV_FALLBACK_UNPROVEN};

    // ---- 合成フィクスチャ ----

    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// 64-bit largesize の atom。
    fn atom64(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 16);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(&((payload.len() + 16) as u64).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// 入れ子でサイズ 0 の atom（復旧扱い）。
    fn atom_size_zero(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn ftyp(major_brand: &[u8; 4]) -> Vec<u8> {
        let mut payload = major_brand.to_vec();
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(major_brand);
        atom(b"ftyp", &payload)
    }

    fn hdlr() -> Vec<u8> {
        // ISO の hdlr は FullBox。QuickTime 形式でも先頭 4 バイトが 0 でなければ
        // 判別に影響しないため、同じバイト列を両方に使う。
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(b"mdir");
        payload.extend_from_slice(b"appl");
        payload.extend_from_slice(&[0u8; 9]);
        payload.extend_from_slice(b"\0");
        atom(b"hdlr", &payload)
    }

    fn quicktime_hdlr() -> Vec<u8> {
        let mut payload = b"mdta".to_vec();
        payload.extend_from_slice(b"appl");
        payload.extend_from_slice(&[0u8; 9]);
        payload.extend_from_slice(b"\0");
        atom(b"hdlr", &payload)
    }

    fn keys_atom(names: &[&str]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(names.len() as u32).to_be_bytes());
        for name in names {
            let mut entry = vec![0u8; 4];
            entry.extend_from_slice(b"mdta");
            entry.extend_from_slice(name.as_bytes());
            let size = entry.len() as u32;
            entry[0..4].copy_from_slice(&size.to_be_bytes());
            payload.extend_from_slice(&entry);
        }
        atom(b"keys", &payload)
    }

    fn data_atom(data_type: u32, value: &[u8]) -> Vec<u8> {
        data_atom_with_locale(data_type, 0, 0, value)
    }

    fn data_atom_with_locale(data_type: u32, country: u16, language: u16, value: &[u8]) -> Vec<u8> {
        let mut payload = data_type.to_be_bytes().to_vec();
        payload.extend_from_slice(&country.to_be_bytes());
        payload.extend_from_slice(&language.to_be_bytes());
        payload.extend_from_slice(value);
        atom(b"data", &payload)
    }

    fn mdta_item(index: u32, datas: Vec<Vec<u8>>) -> Vec<u8> {
        let mut payload = Vec::new();
        for data in datas {
            payload.extend_from_slice(&data);
        }
        atom(&index.to_be_bytes(), &payload)
    }

    fn named_item(name: &[u8; 4], datas: Vec<Vec<u8>>) -> Vec<u8> {
        let mut payload = Vec::new();
        for data in datas {
            payload.extend_from_slice(&data);
        }
        atom(name, &payload)
    }

    fn freeform_item(mean: &str, name: &str, datas: Vec<Vec<u8>>) -> Vec<u8> {
        let mut mean_payload = vec![0u8; 4];
        mean_payload.extend_from_slice(mean.as_bytes());
        let mut name_payload = vec![0u8; 4];
        name_payload.extend_from_slice(name.as_bytes());
        let mut payload = atom(b"mean", &mean_payload);
        payload.extend_from_slice(&atom(b"name", &name_payload));
        for data in datas {
            payload.extend_from_slice(&data);
        }
        atom(b"----", &payload)
    }

    fn ilst(items: Vec<Vec<u8>>) -> Vec<u8> {
        let mut payload = Vec::new();
        for item in items {
            payload.extend_from_slice(&item);
        }
        atom(b"ilst", &payload)
    }

    fn iso_meta(children: Vec<Vec<u8>>) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&hdlr());
        for child in children {
            payload.extend_from_slice(&child);
        }
        atom(b"meta", &payload)
    }

    fn quicktime_meta(children: Vec<Vec<u8>>) -> Vec<u8> {
        let mut payload = quicktime_hdlr();
        for child in children {
            payload.extend_from_slice(&child);
        }
        atom(b"meta", &payload)
    }

    fn mp4(brand: &[u8; 4], atoms: Vec<Vec<u8>>) -> Vec<u8> {
        let mut out = ftyp(brand);
        for atom in atoms {
            out.extend_from_slice(&atom);
        }
        out
    }

    fn mdta_file(keys: &[&str], items: Vec<Vec<u8>>) -> Vec<u8> {
        mp4(
            b"isom",
            vec![atom(
                b"moov",
                &[
                    atom(b"udta", &iso_meta(vec![keys_atom(keys), ilst(items)])),
                    atom(b"mdat", b"0123456789abcdef"),
                ]
                .concat(),
            )],
        )
    }

    fn bodies(scan: &IsobmffScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn keywords(scan: &IsobmffScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.keyword.as_deref())
            .collect()
    }

    fn details(scan: &IsobmffScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.detail.as_deref())
            .collect()
    }


    // ---- 形式判定 ----

    #[test]
    fn detect_reports_mp4_mov_and_m4a_from_the_major_brand() {
        assert_eq!(detect(&mp4(b"isom", vec![])), Some(Format::Mp4));
        assert_eq!(detect(&mp4(b"qt  ", vec![])), Some(Format::Mov));
        assert_eq!(detect(&mp4(b"M4A ", vec![])), Some(Format::M4a));
        assert_eq!(detect(&mp4(b"M4B ", vec![])), Some(Format::M4a));
        assert_eq!(detect(b"\x89PNG\r\n\x1a\n\0\0\0\0"), None);
        assert_eq!(detect(b""), None);
        assert_eq!(detect(&ftyp_with_64bit_size()), Some(Format::Mp4));
    }

    fn ftyp_with_64bit_size() -> Vec<u8> {
        let mut payload = b"isom".to_vec();
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(b"isom");
        atom64(b"ftyp", &payload)
    }

    // ---- mdta keys/ilst ----

    #[test]
    fn reads_mdta_keys_and_ilst_with_utf8_data() {
        let file = mdta_file(
            &["prompt", "workflow", "invokeai_metadata"],
            vec![
                mdta_item(1, vec![data_atom(1, b"a cat")]),
                mdta_item(2, vec![data_atom(1, br#"{"nodes":[]}"#)]),
                mdta_item(3, vec![data_atom(1, br#"{"steps":30}"#)]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.format, Format::Mp4);
        assert_eq!(bodies(&scan), ["a cat", r#"{"nodes":[]}"#, r#"{"steps":30}"#]);
        assert_eq!(
            keywords(&scan),
            [Some("prompt"), Some("workflow"), Some("invokeai_metadata")]
        );
        assert_eq!(
            scan.records.iter().map(|record| record.label.as_ref()).collect::<Vec<_>>(),
            ["prompt", "workflow", "InvokeAI"]
        );
        assert!(scan.records.iter().all(|record| record.source == Source::Mp4Meta));
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn reads_fully_qualified_mdta_keys_by_their_leaf() {
        let file = mdta_file(
            &["com.apple.quicktime.prompt", "com.apple.quicktime.model"],
            vec![
                mdta_item(1, vec![data_atom(1, b"qualified prompt")]),
                mdta_item(2, vec![data_atom(1, b"some-model")]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["qualified prompt", "some-model"]);
        assert_eq!(
            keywords(&scan),
            [
                Some("com.apple.quicktime.prompt"),
                Some("com.apple.quicktime.model")
            ]
        );
        assert_eq!(scan.records[0].label, "prompt");
        assert_eq!(scan.records[1].label, "Model");
    }

    #[test]
    fn unregistered_keys_are_still_returned_with_a_generic_label() {
        let file = mdta_file(
            &["com.example.custom_key"],
            vec![mdta_item(1, vec![data_atom(1, b"kept anyway")])],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["kept anyway"]);
        assert_eq!(scan.records[0].label, "custom_key");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("com.example.custom_key"));
    }

    // ---- data atom の分岐 ----

    #[test]
    fn decodes_utf16be_and_shift_jis_data_types() {
        let utf16be: Vec<u8> = "日本語".encode_utf16().flat_map(u16::to_be_bytes).collect();
        // "日本" の Shift-JIS（0x93FA 0x967B）。
        let shift_jis = vec![0x93, 0xFA, 0x96, 0x7B];
        let file = mdta_file(
            &["title", "comment"],
            vec![
                mdta_item(1, vec![data_atom(2, &utf16be)]),
                mdta_item(2, vec![data_atom(3, &shift_jis)]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["日本語", "日本"]);
    }

    #[test]
    fn keeps_every_data_atom_of_one_item_with_its_locale() {
        let utf16be: Vec<u8> = "second".encode_utf16().flat_map(u16::to_be_bytes).collect();
        let file = mdta_file(
            &["title"],
            vec![mdta_item(
                1,
                vec![
                    data_atom_with_locale(1, 0, 0x15C7, b"first"),
                    data_atom_with_locale(2, 1, 0x0409, &utf16be),
                ],
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["first", "second"]);
        assert_eq!(details(&scan)[0], Some("country=0;language=5575"));
        assert_eq!(details(&scan)[1], Some("country=1;language=1033"));
    }

    #[test]
    fn binary_data_is_reported_as_presence_with_byte_length() {
        let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let file = mdta_file(
            &["covr"],
            vec![mdta_item(1, vec![data_atom(13, &jpeg_bytes)])],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), [""]);
        assert_eq!(details(&scan)[0], Some("data-type=13;bytes=6"));
    }

    #[test]
    fn reads_freeform_items_with_namespace() {
        let file = mdta_file(
            &[],
            vec![
                freeform_item("com.apple.quicktime", "prompt", vec![data_atom(1, b"free prompt")]),
                freeform_item("org.example", "custom.key", vec![data_atom(1, b"custom")]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["free prompt", "custom"]);
        assert_eq!(keywords(&scan), [Some("prompt"), Some("custom.key")]);
        assert_eq!(scan.records[0].label, "prompt");
        assert_eq!(scan.records[1].label, "key");
        assert_eq!(
            details(&scan)[0],
            Some("origin=freeform;namespace=com.apple.quicktime")
        );
    }

    #[test]
    fn reads_itunes_style_items_under_ilst_without_keys() {
        let file = mdta_file(
            &[],
            vec![named_item(b"\xA9cmt", vec![data_atom(1, b"a legacy comment")])],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["a legacy comment"]);
        assert_eq!(scan.records[0].source, Source::Mp4Meta);
        assert_eq!(scan.records[0].label, "Comment");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("\u{a9}cmt"));
    }

    // ---- meta の形式判別 ----

    #[test]
    fn reads_metadata_from_64bit_sized_atoms() {
        let file = mp4(
            b"isom",
            vec![atom64(
                b"moov",
                &atom64(
                    b"udta",
                    &iso_meta(vec![
                        keys_atom(&["prompt"]),
                        ilst(vec![mdta_item(1, vec![data_atom(1, b"64-bit prompt")])]),
                    ]),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["64-bit prompt"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn top_level_zero_size_atom_extends_to_the_end_of_the_file() {
        let mut file = ftyp(b"isom");
        // サイズ 0 の mdat。トップレベルではファイル末尾までとみなす。
        file.extend_from_slice(&0u32.to_be_bytes());
        file.extend_from_slice(b"mdat");
        file.extend_from_slice(b"the rest of the file");
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn reads_both_quicktime_and_iso_meta_layouts() {
        let quicktime = mp4(
            b"qt  ",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &quicktime_meta(vec![
                        keys_atom(&["prompt"]),
                        ilst(vec![mdta_item(1, vec![data_atom(1, b"qt prompt")])]),
                    ]),
                ),
            )],
        );
        let quicktime_scan = super::scan(&quicktime).expect("isobmff");
        assert_eq!(bodies(&quicktime_scan), ["qt prompt"]);
        assert_eq!(quicktime_scan.format, Format::Mov);

        let iso = mdta_file(&["prompt"], vec![mdta_item(1, vec![data_atom(1, b"iso prompt")])]);
        let iso_scan = super::scan(&iso).expect("isobmff");
        assert_eq!(bodies(&iso_scan), ["iso prompt"]);
    }

    #[test]
    fn meta_without_hdlr_layout_is_reported_incomplete() {
        // version/flags 無し・hdlr 無しの meta。どちらの形式とも判定できない。
        let mut meta_payload = b"nope".to_vec();
        meta_payload.extend_from_slice(&keys_atom(&["prompt"]));
        meta_payload.extend_from_slice(&ilst(vec![mdta_item(1, vec![data_atom(1, b"x")])]));
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"udta", &atom(b"meta", &meta_payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::StructureUnresolved));
    }

    // ---- 旧式 udta ----

    #[test]
    fn reads_legacy_udta_text_entries_by_language_code() {
        let mut payload = Vec::new();
        let mac_text = b"Mac text";
        payload.extend_from_slice(&((mac_text.len() + 4) as u16).to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(mac_text);
        let utf8_text = "ISO text".as_bytes();
        payload.extend_from_slice(&((utf8_text.len() + 4) as u16).to_be_bytes());
        payload.extend_from_slice(&0x400u16.to_be_bytes());
        payload.extend_from_slice(utf8_text);

        let file = mp4(
            b"qt  ",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &[
                        atom(b"\xA9cmt", &payload),
                        atom(b"\xA9nam", &payload[..(mac_text.len() + 4)]),
                    ]
                    .concat(),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["Mac text", "ISO text", "Mac text"]);
        assert!(scan.records.iter().all(|record| record.source == Source::Mp4Legacy));
        assert_eq!(scan.records[0].label, "Comment");
        assert_eq!(scan.records[0].detail.as_deref(), Some("decoding=mac-approx"));
        assert_eq!(scan.records[1].detail, None);
        assert_eq!(scan.records[2].label, "Title");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_size_field_excluding_the_header_is_accepted() {
        // Apple や ffmpeg は「サイズ＝テキスト長」で書く（仕様の「ヘッダを含む」と違う）。
        let text = b"a title";
        let mut payload = Vec::new();
        payload.extend_from_slice(&(text.len() as u16).to_be_bytes());
        payload.extend_from_slice(&0x55C4u16.to_be_bytes());
        payload.extend_from_slice(text);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9nam", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["a title"]);
        assert_eq!(scan.records[0].label, "Title");
        assert_eq!(scan.records[0].detail, None);
    }

    #[test]
    fn legacy_udta_unspecified_macintosh_language_is_treated_as_mac() {
        let text = b"unspecified";
        let mut payload = Vec::new();
        payload.extend_from_slice(&((text.len() + 4) as u16).to_be_bytes());
        payload.extend_from_slice(&0x7FFFu16.to_be_bytes());
        payload.extend_from_slice(text);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9des", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["unspecified"]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("decoding=mac-approx"));
    }

    #[test]
    fn legacy_udta_without_entry_structure_falls_back_to_heuristic_decoding() {
        let file = mp4(
            b"qt  ",
            vec![atom(
                b"moov",
                &atom(b"udta", &atom(b"\xA9cmt", b"plain legacy text")),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["plain legacy text"]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("decoding=heuristic"));
    }

    // ---- ftyp 無しの QuickTime ----

    #[test]
    fn reads_ftyp_less_quicktime_files() {
        // 古典的な .mov（ftyp 無し、wide→mdat→moov）。
        let moov = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"no ftyp prompt")])]),
                ]),
            ),
        );
        let mut file = atom(b"wide", &[]);
        file.extend_from_slice(&atom(b"mdat", b"media"));
        file.extend_from_slice(&moov);

        assert_eq!(detect(&file), Some(Format::Mov));
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["no ftyp prompt"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn a_non_atom_stream_is_not_detected_as_isobmff() {
        assert_eq!(detect(b"RIFF\x00\x00\x00\x00WAVE"), None);
        assert_eq!(detect(b"fLaC\x00\x00\x00\x00"), None);
        assert_eq!(detect(b"OggS\x00\x00\x00\x00"), None);
        // サイズがファイル長を超える atom は受けない。
        let mut broken = 1000u32.to_be_bytes().to_vec();
        broken.extend_from_slice(b"moov");
        assert_eq!(detect(&broken), None);
    }

    // ---- keys のスコープ ----

    #[test]
    fn keys_are_scoped_to_their_own_meta() {
        // 最初の meta は keys A 群、2 番目の meta は keys B 群。
        let first = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"first meta")])]),
                ]),
            ),
        );
        let second_meta = iso_meta(vec![
            keys_atom(&["workflow"]),
            ilst(vec![mdta_item(1, vec![data_atom(1, b"second meta")])]),
        ]);
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&first);
        file.extend_from_slice(&atom(b"moov", &atom(b"udta", &second_meta)));

        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["first meta", "second meta"]);
        assert_eq!(keywords(&scan), [Some("prompt"), Some("workflow")]);
    }

    #[test]
    fn a_meta_without_keys_does_not_reuse_an_earlier_key_table() {
        let first = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"first meta")])]),
                ]),
            ),
        );
        // keys を持たない meta（数値項のみ）。
        let second_meta = iso_meta(vec![ilst(vec![mdta_item(
            1,
            vec![data_atom(1, b"orphan item")],
        )])]);
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&first);
        file.extend_from_slice(&atom(b"moov", &atom(b"udta", &second_meta)));

        let scan = super::scan(&file).expect("isobmff");
        // 古い keys で解決されないこと（レコードにならない）。キーを解決できない項の
        // data は落とすため未完となる。
        assert_eq!(bodies(&scan), ["first meta"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- 復旧印のスコープ ----

    #[test]
    fn a_recovered_trak_does_not_mark_later_structural_records() {
        // 1 つ目の trak にサイズ 0 の復旧対象 udta を置く。
        let item = mdta_item(1, vec![data_atom(1, b"recovered prompt")]);
        let meta = iso_meta(vec![keys_atom(&["prompt"]), atom_size_zero(b"ilst", &item)]);
        let recovered = atom(
            b"trak",
            &atom(b"udta", &meta),
        );
        // 2 つ目の trak は構造的に正常。
        let structural = atom(
            b"trak",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["workflow"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"structural workflow")])]),
                ]),
            ),
        );
        // 後続のトップレベル udta の XMP も構造的に正常。
        let packet = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>structural xmp</d:description></rdf:Description></rdf:RDF></x:xmpmeta>";
        let file = mp4(
            b"isom",
            vec![
                atom(
                    b"moov",
                    &[recovered, structural].concat(),
                ),
                atom(b"udta", &atom(b"XMP_", packet)),
            ],
        );

        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(
            bodies(&scan),
            ["recovered prompt", "structural workflow", "structural xmp"]
        );
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(scan.records[1].detail, None);
        assert_eq!(scan.records[2].detail, None);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- 旧式 udta の上限 ----

    #[test]
    fn legacy_udta_text_over_the_block_limit_is_skipped_as_incomplete() {
        let oversized = atom(b"\xA9cmt", &vec![b'x'; MAX_BLOCK_BYTES + 1]);
        let file = mp4(
            b"qt  ",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &[
                        oversized,
                        iso_meta(vec![
                            keys_atom(&["prompt"]),
                            ilst(vec![mdta_item(1, vec![data_atom(1, b"kept prompt")])]),
                        ]),
                    ]
                    .concat(),
                ),
            )],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["kept prompt"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn an_item_key_that_cannot_be_resolved_is_reported_incomplete() {
        // keys は 1 件だけなのに項番 3 を指す項がある。
        let file = mdta_file(
            &["prompt"],
            vec![
                mdta_item(1, vec![data_atom(1, b"first")]),
                mdta_item(3, vec![data_atom(1, b"orphan")]),
            ],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["first"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_freeform_item_without_mean_and_name_is_reported_incomplete() {
        let mut item = b"----".to_vec();
        let payload = data_atom(1, b"orphan freeform");
        // サイズと種別を書く。
        item.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        item.extend_from_slice(&payload);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(b"udta", &iso_meta(vec![keys_atom(&[]), ilst(vec![item])])),
            )],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_utf16be_value_loses_its_byte_order_mark() {
        let mut value = vec![0xFE, 0xFF];
        for unit in "prompt".encode_utf16() {
            value.extend_from_slice(&unit.to_be_bytes());
        }
        let file = mdta_file(
            &["prompt"],
            vec![mdta_item(1, vec![data_atom(2, &value)])],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["prompt"]);
    }

    #[test]
    fn legacy_text_ending_with_a_fake_entry_header_is_not_truncated() {
        // 「サイズ＝テキスト長」形式で、テキスト末尾が 00 04 xx xx。
        let text: &[u8] = b"a title\x00\x04\x00\x00";
        let mut payload = Vec::new();
        payload.extend_from_slice(&(text.len() as u16).to_be_bytes());
        payload.extend_from_slice(&0x55C4u16.to_be_bytes());
        payload.extend_from_slice(text);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9nam", &payload)))],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].body.as_bytes(), text);
    }

    // ---- XMP ----

    #[test]
    fn reads_xmp_from_udta_xmp_atom_and_xmp_uuid() {
        let packet = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>mp4 xmp</d:description></rdf:Description></rdf:RDF></x:xmpmeta>";
        let mut uuid_payload = XMP_UUID.to_vec();
        uuid_payload.extend_from_slice(packet);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &[atom(b"XMP_", packet), atom(b"uuid", &uuid_payload)].concat(),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["mp4 xmp", "mp4 xmp"]);
        assert!(scan.records.iter().all(|record| record.source == Source::Mp4Xmp));
    }

    #[test]
    fn ignores_uuid_atoms_with_other_usertypes() {
        let mut payload = [0u8; 16].to_vec();
        payload.extend_from_slice(b"not xmp");
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"uuid", &payload))],
        );
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    // ---- 上限・復旧・フォールバック ----

    #[test]
    fn nested_zero_size_atom_marks_records_unproven() {
        // ilst のサイズが 0。親（meta）の終端までとみなす復旧経路。
        let item = mdta_item(1, vec![data_atom(1, b"recovered prompt")]);
        let meta = iso_meta(vec![keys_atom(&["prompt"]), atom_size_zero(b"ilst", &item)]);
        let file = mp4(b"isom", vec![atom(b"moov", &atom(b"udta", &meta))]);

        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["recovered prompt"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::StructureUnresolved));
    }

    #[test]
    fn fallback_search_finds_moov_after_a_broken_top_level_atom() {
        let moov = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"fallback prompt")])]),
                ]),
            ),
        );
        // 先頭にサイズ不正の atom を置いて主経路を壊す。
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&atom(b"mdat", b"payload"));
        file.extend_from_slice(&moov);

        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["fallback prompt"]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some(AV_FALLBACK_UNPROVEN)
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::StructureUnresolved));
    }

    #[test]
    fn fallback_signature_inside_mdat_never_yields_unmarked_records() {
        // メディア本体の中に moov シグネチャ様のバイト列を置く。主経路が壊れて
        // フォールバックが拾った場合でも、印の無いレコードは出ない。
        let fake_meta = iso_meta(vec![
            keys_atom(&["prompt"]),
            ilst(vec![mdta_item(1, vec![data_atom(1, b"fake payload prompt")])]),
        ]);
        let fake_moov = atom(b"moov", &atom(b"udta", &fake_meta));
        let mut mdat_payload = b"media bytes".to_vec();
        mdat_payload.extend_from_slice(&fake_moov);
        mdat_payload.extend_from_slice(b"media bytes");

        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&atom(b"mdat", &mdat_payload));

        let scan = scan(&file).expect("isobmff");
        assert!(!scan.records.is_empty());
        for record in &scan.records {
            assert!(
                record
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.split(';').any(|token| token == AV_FALLBACK_UNPROVEN)),
                "unmarked record: {record:?}"
            );
        }
    }

    #[test]
    fn fallback_that_finds_nothing_reports_fallback_failed() {
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&atom(b"mdat", b"no moov here"));
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::FallbackNotFound));
    }

    #[test]
    fn normal_skip_of_mdat_payload_does_not_produce_records_or_incomplete() {
        let mut mdat = b"prompt = not metadata".to_vec();
        mdat.extend_from_slice(&atom(b"moov", b"fake inside mdat"));
        let file = mp4(
            b"isom",
            vec![
                atom(b"mdat", &mdat),
                atom(
                    b"moov",
                    &atom(
                        b"udta",
                        &iso_meta(vec![
                            keys_atom(&["prompt"]),
                            ilst(vec![mdta_item(1, vec![data_atom(1, b"real prompt")])]),
                        ]),
                    ),
                ),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["real prompt"]);
        assert_eq!(scan.incomplete, None);
        assert_eq!(scan.records[0].detail, None);
    }

    #[test]
    fn ilst_key_resolution_is_borrowed_for_data_less_items() {
        // 処理量（clone 回数）自体は assert しない。旧実装では 4096 項×16 MiB の
        // clone で実用上破綻する規模を結果と完了で固定する。
        let key = "k".repeat(16 * 1024 * 1024);
        let items: Vec<Vec<u8>> = (0..4096).map(|_| mdta_item(1, vec![])).collect();
        let file = mdta_file(&[key.as_str()], items);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn keys_limit_validation_precedes_count_limit() {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&4097u32.to_be_bytes());
        for index in 0..4096 {
            let name = format!("k{index}");
            let size = (8 + name.len()) as u32;
            payload.extend_from_slice(&size.to_be_bytes());
            payload.extend_from_slice(b"mdta");
            payload.extend_from_slice(name.as_bytes());
        }
        // 4097 件目はサイズが不正（8 未満）。
        payload.extend_from_slice(&7u32.to_be_bytes());
        payload.extend_from_slice(b"mdta");
        let keys = atom(b"keys", &payload);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &iso_meta(vec![keys, ilst(vec![mdta_item(1, vec![data_atom(1, b"v")])])]),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_clone_budget_accumulates_across_items() {
        let key = "k".repeat(8 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..3).map(|_| data_atom(1, b"v")).collect();
        let items = vec![mdta_item(1, datas.clone()), mdta_item(1, datas)];
        let file = mdta_file(&[key.as_str()], items);
        let scan = scan(&file).expect("isobmff");
        // 1 レコード 16 MiB × 4 件で予算 64 MiB。項単位リセットなら 6 件になる。
        assert_eq!(scan.records.len(), 4);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn freeform_sanitized_length_is_cached_per_item() {
        let mean1 = "m".repeat(100);
        let mean2 = "n".repeat(200);
        let file = mdta_file(
            &["prompt"],
            vec![
                freeform_item(&mean1, "", vec![data_atom(1, b"v1")]),
                freeform_item(&mean2, "", vec![data_atom(1, b"v2")]),
            ],
        );
        crate::record::reset_sanitized_len_calls();
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["v1", "v2"]);
        assert_eq!(crate::record::sanitized_len_call_count(), 2);
        assert_eq!(scan.records[0].keyword.as_deref(), Some(mean1.as_str()));
        assert_eq!(scan.records[1].keyword.as_deref(), Some(mean2.as_str()));
    }

    #[test]
    fn children_consistency_accepts_exact_remaining_steps() {
        let bytes = atom(b"free", &[]);
        let mut steps = MAX_ATOM_STEPS - 1;
        assert!(super::children_are_consistent(&bytes, 0, bytes.len(), &mut steps));
        let mut steps = MAX_ATOM_STEPS;
        assert!(!super::children_are_consistent(&bytes, 0, bytes.len(), &mut steps));
    }

    #[test]
    fn fallback_children_validation_accumulates_across_candidates() {
        let free = atom(b"free", &[]);
        let mut first_children = Vec::with_capacity(free.len() * 520_000 + 4);
        for _ in 0..520_000 {
            first_children.extend_from_slice(&free);
        }
        first_children.extend_from_slice(b"junk");
        let faulty_moov = atom(b"moov", &first_children);
        let real = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"kept")])]),
                ]),
            ),
        );
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&faulty_moov);
        file.extend_from_slice(&faulty_moov);
        file.extend_from_slice(&real);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_first_record_exception_is_shared_across_blocks_in_meta() {
        let huge_key = "k".repeat(33 * 1024 * 1024);
        let item = mdta_item(1, vec![data_atom(1, b"v")]);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &iso_meta(vec![
                        keys_atom(&[huge_key.as_str()]),
                        ilst(vec![item.clone()]),
                        ilst(vec![item]),
                    ]),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        // 1 つ目の ilst の 1 レコードだけが例外で保持され、2 つ目の ilst は例外を共有しない。
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn legacy_udta_both_forms_empty_payload_prefers_spec_form() {
        let payload = [0u8, 4, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0];
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["\0\0\0\0"]);
    }

    #[test]
    fn legacy_udta_both_forms_truncated_payload_completes_capped() {
        let unit = [0u8, 6, 0, 0, 0, 0, 0, 4, 0, 0];
        let mut payload = Vec::with_capacity(unit.len() * 4098);
        for _ in 0..4098 {
            payload.extend_from_slice(&unit);
        }
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        // 長さ形が選ばれたことを本文長と内容で区別する（仕様形なら長さ 2）。
        assert_eq!(bodies(&scan)[0], "\0\0\0\u{4}\0\0");
    }

    #[test]
    fn legacy_udta_one_form_none_uses_the_valid_form() {
        // 全 0 の payload は仕様形では None（サイズ 0 が 4 未満）、長さ形では空エントリ列。
        let payload = [0u8; 16];
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let empty = scan(&file).expect("isobmff");
        assert!(empty.records.is_empty());
        assert_eq!(empty.incomplete, None);

        // 逆方向: 長さ形は None（テキスト長 5 が payload を超える）、仕様形は有効。
        let payload = [0u8, 5, 0, 0, b'x'];
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let reverse = scan(&file).expect("isobmff");
        assert_eq!(bodies(&reverse), ["x"]);
        assert_eq!(reverse.incomplete, None);
    }

    #[test]
    fn ilst_clone_budget_is_shared_across_blocks_in_meta() {
        let key = "k".repeat(4 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..8).map(|_| data_atom(1, b"v")).collect();
        let item = mdta_item(1, datas);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(
                    b"udta",
                    &iso_meta(vec![
                        keys_atom(&[key.as_str()]),
                        ilst(vec![item.clone()]),
                        ilst(vec![item]),
                    ]),
                ),
            )],
        );
        let scan = scan(&file).expect("isobmff");
        // 共有キーの複製予算は meta 全体で 64 MiB。最初の ilst 8 件で使い切り、
        // 2 つ目の ilst のレコードは棄却される。
        assert_eq!(scan.records.len(), 8);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_shared_key_budget_spans_many_blocks() {
        let key = "k".repeat(4 * 1024 * 1024);
        let item = mdta_item(1, vec![data_atom(1, b"v")]);
        let mut children = vec![keys_atom(&[key.as_str()])];
        for _ in 0..32 {
            children.push(ilst(vec![item.clone()]));
        }
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"udta", &iso_meta(children)))],
        );
        let scan = scan(&file).expect("isobmff");
        // 1 レコード 8 MiB、meta 共有予算 64 MiB → 8 件。ブロック単位リセットなら 32 件完了。
        assert_eq!(scan.records.len(), 8);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_clone_budget_exact_exception_and_zero_cost() {
        // ちょうど 64 MiB（2 MiB キー×16 件）。
        let key = "k".repeat(2 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..16).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&[key.as_str()], vec![mdta_item(1, datas)]);
        let exact = scan(&file).expect("isobmff");
        assert_eq!(exact.records.len(), 16);
        assert_eq!(exact.incomplete, None);

        // 初回例外（33 MiB キーは 1 レコード 66 MiB > 64 MiB、1 件目のみ保持）。
        let huge_key = "k".repeat(33 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..2).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&[huge_key.as_str()], vec![mdta_item(1, datas)]);
        let exception = scan(&file).expect("isobmff");
        assert_eq!(exception.records.len(), 1);
        assert_eq!(exception.incomplete, Some(ScanIncompleteReason::LimitReached));

        // 空キーは複製コスト 0。
        let datas: Vec<Vec<u8>> = (0..3).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&[""], vec![mdta_item(1, datas)]);
        let zero = scan(&file).expect("isobmff");
        assert_eq!(zero.records.len(), 3);
        assert_eq!(zero.incomplete, None);
        assert!(zero
            .records
            .iter()
            .all(|record| record.keyword.as_deref() == Some("")));
    }

    #[test]
    fn ilst_zero_cost_consumes_exception_and_continues_after_rejection() {
        let huge_key = "k".repeat(33 * 1024 * 1024);
        let file = mdta_file(
            &["", huge_key.as_str()],
            vec![
                mdta_item(1, vec![data_atom(1, b"v")]),
                mdta_item(2, vec![data_atom(1, b"v")]),
                mdta_item(1, vec![data_atom(1, b"w")]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        // 1 件目（空キー・コスト 0）が例外を消費し、2 件目（66 MiB）は棄却。
        // 3 件目（コスト 0）は棄却後も生成される。
        assert_eq!(bodies(&scan), ["v", "w"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_zero_cost_record_is_allowed_after_budget_exhaustion() {
        let key = "k".repeat(2 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..16).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(
            &["", key.as_str()],
            vec![
                mdta_item(2, datas),
                mdta_item(1, vec![data_atom(1, b"z")]),
            ],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 17);
        assert_eq!(scan.incomplete, None);
        assert_eq!(scan.records.last().unwrap().body, "z");
    }

    #[test]
    fn freeform_mean_namespace_cost_is_exact_at_the_budget_boundary() {
        let mean = "m".repeat(20004);
        let datas: Vec<Vec<u8>> = (0..3351).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&["prompt"], vec![freeform_item(&mean, "n", datas)]);
        let scan = scan(&file).expect("isobmff");
        // namespace= の 10 バイトを含むコストで 3350 件。数え忘れると 3351 件完了になる。
        assert_eq!(scan.records.len(), 3350);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn block_count_rejection_does_not_charge_clone_budget() {
        let key1 = "a".repeat(4000);
        let key2 = "b".repeat(17_169_000);
        let small_items: Vec<Vec<u8>> = (0..4097)
            .map(|_| mdta_item(1, vec![data_atom(1, b"v")]))
            .collect();
        let item2 = mdta_item(2, vec![data_atom(1, b"kept")]);
        let children = vec![
            keys_atom(&[key1.as_str(), key2.as_str()]),
            ilst(small_items),
            ilst(vec![item2]),
        ];
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"udta", &iso_meta(children)))],
        );
        let scan = scan(&file).expect("isobmff");
        // ilst1 は 4096 件でブロック上限。4097 件目は課金されないため、2 つ目の ilst の
        // 34,338,000 バイト（残り予算 34,340,864）が予算内で採用される。
        assert_eq!(scan.records.len(), 4097);
        assert_eq!(scan.records.last().unwrap().body, "kept");
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn fallback_children_validation_shares_step_budget() {
        let free = atom(b"free", &[]);
        let mut moov_payload = Vec::with_capacity(free.len() * (MAX_ATOM_STEPS + 1));
        for _ in 0..MAX_ATOM_STEPS + 1 {
            moov_payload.extend_from_slice(&free);
        }
        let moov = atom(b"moov", &moov_payload);
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&moov);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn keys_limit_is_reported_incomplete() {
        // keys の件数上限（4096）。ilst は 1 項だけなので items 上限とは分離。
        let keys: Vec<String> = (1..=4097).map(|index| format!("key{index}")).collect();
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let items = vec![mdta_item(1, vec![data_atom(1, b"v")])];
        let file = mdta_file(&key_refs, items);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_record_limit_is_reported_incomplete() {
        // 1 項に 5000 個の data。レコード単位の 4096 件で打ち切る。
        let datas: Vec<Vec<u8>> = (0..5000).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&["prompt"], vec![mdta_item(1, datas)]);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_record_limit_exactly_with_trailing_free_completes() {
        let items: Vec<Vec<u8>> = (0..4096)
            .map(|_| mdta_item(1, vec![data_atom(1, b"v")]))
            .collect();
        let mut items = items;
        items.push(named_item(b"free", vec![]));
        let file = mdta_file(&["prompt"], items);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_entries_are_capped_at_the_block_record_limit() {
        let mut payload = Vec::new();
        for index in 0..5000 {
            let text = format!("v{}", index % 10);
            let size = (text.len() + 4) as u16;
            payload.extend_from_slice(&size.to_be_bytes());
            payload.extend_from_slice(&0x55C4u16.to_be_bytes());
            payload.extend_from_slice(text.as_bytes());
        }
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn total_record_limit_exactly_completes() {
        let mut children = vec![keys_atom(&["prompt"])];
        for block in 0..4 {
            let items: Vec<Vec<u8>> = (0..4096)
                .map(|index| {
                    let value = format!("v{}", block * 4096 + index);
                    mdta_item(1, vec![data_atom(1, value.as_bytes())])
                })
                .collect();
            children.push(ilst(items));
        }
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"udta", &iso_meta(children)))],
        );
        let scan = scan(&file).expect("isobmff");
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
    fn ilst_unresolvable_item_with_many_data_is_not_limit_reached() {
        let datas: Vec<Vec<u8>> = (0..4097).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(
            &["prompt"],
            vec![named_item(&[0u8; 4], datas)],
        );
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_broken_freeform_with_many_data_is_unresolved() {
        let mut datas = Vec::new();
        for _ in 0..4097 {
            datas.extend_from_slice(&data_atom(1, b"v"));
        }
        let item = atom(b"----", &datas);
        let file = mdta_file(&["prompt"], vec![item]);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_multi_item_record_limit_is_reported_incomplete() {
        let items: Vec<Vec<u8>> = (0..4097)
            .map(|_| mdta_item(1, vec![data_atom(1, b"v")]))
            .collect();
        let file = mdta_file(&["prompt"], items);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_long_key_normalization_is_cached_for_many_data() {
        // 8 MiB のドット無しキー＋複数項・多数 data。正規化呼び出し回数で
        // 項ごと・候補ごとの再走査への退行を決定的に検出する。
        let key = "k".repeat(8 * 1024 * 1024);
        let items: Vec<Vec<u8>> = (0..100)
            .map(|_| {
                let datas: Vec<Vec<u8>> = (0..4).map(|_| data_atom(1, b"v")).collect();
                mdta_item(1, datas)
            })
            .collect();
        let file = mdta_file(&[key.as_str()], items);
        crate::av_keys::reset_normalize_calls();
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert!(scan
            .records
            .iter()
            .all(|record| record.keyword.as_deref() == Some(key.as_str())));
        // keys 項 1 回のみ（項ごと・data ごとの再走査なら 100〜400 回）。
        assert_eq!(crate::av_keys::normalize_call_count(), 1);
    }

    #[test]
    fn freeform_mean_key_normalization_is_cached_for_many_data() {
        // name を空にして key_name を 8 MiB の mean にし、data 4097 件で走査回数を踏む。
        let mean = "m".repeat(8 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..4097).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&["prompt"], vec![freeform_item(&mean, "", datas)]);
        crate::av_keys::reset_normalize_calls();
        crate::record::reset_sanitized_len_calls();
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.len() < 4097);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert!(scan
            .records
            .iter()
            .all(|record| record.keyword.as_deref() == Some(mean.as_str())));
        // keys 項 1 回＋freeform 項 1 回のみ。サニタイズ後長も項ごとに 1 回だけ。
        assert_eq!(crate::av_keys::normalize_call_count(), 2);
        assert_eq!(crate::record::sanitized_len_call_count(), 1);
    }

    fn fallback_mp4(meta: Vec<u8>) -> Vec<u8> {
        let moov = atom(b"moov", &atom(b"udta", &meta));
        let mut file = ftyp(b"isom");
        file.extend_from_slice(&4u32.to_be_bytes());
        file.extend_from_slice(b"junk");
        file.extend_from_slice(&moov);
        file
    }

    #[test]
    fn ilst_fallback_marker_cost_matches_exact_detail_length() {
        // detail 空＋label/keyword 32748＋印 20=32768。4096 項のうち予算で 2048 件。
        let key = "k".repeat(16374);
        let items: Vec<Vec<u8>> = (0..4096)
            .map(|_| mdta_item(1, vec![data_atom(1, b"v")]))
            .collect();
        let meta = iso_meta(vec![keys_atom(&[key.as_str()]), ilst(items)]);
        let scan = scan(&fallback_mp4(meta)).expect("isobmff");
        assert_eq!(scan.records.len(), 2048);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn ilst_fallback_marker_cost_includes_detail_separator() {
        // detail 21 バイト（country=10;language=1）＋印と区切り 21 バイトを含む 1 件 32768。
        let key = "k".repeat(16363);
        let items: Vec<Vec<u8>> = (0..4096)
            .map(|_| mdta_item(1, vec![data_atom_with_locale(1, 10, 1, b"v")]))
            .collect();
        let meta = iso_meta(vec![keys_atom(&[key.as_str()]), ilst(items)]);
        let scan = scan(&fallback_mp4(meta)).expect("isobmff");
        assert_eq!(scan.records.len(), 2048);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        let detail = scan.records[0].detail.as_deref().unwrap_or_default();
        assert!(detail.starts_with("av-fallback-unproven;"), "{detail}");
    }


    #[test]
    fn ilst_fallback_marker_undercharge_is_detected_at_32769() {
        // 1 件 = label/keyword 32726＋detail 22（country=10;language=12）＋印と区切り 21
        // = 32769。64 MiB では 2047 件で打ち切られる（区切りを落とすと 32768 で 2048 件）。
        let key = "k".repeat(16363);
        let items: Vec<Vec<u8>> = (0..4096)
            .map(|_| mdta_item(1, vec![data_atom_with_locale(1, 10, 12, b"v")]))
            .collect();
        let meta = iso_meta(vec![keys_atom(&[key.as_str()]), ilst(items)]);
        let scan = scan(&fallback_mp4(meta)).expect("isobmff");
        assert_eq!(scan.records.len(), 2047);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn ilst_long_key_clone_budget_is_block_wide() {
        let key = "k".repeat(16 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..10).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&[key.as_str()], vec![mdta_item(1, datas)]);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        for record in &scan.records {
            assert_eq!(record.body, "v");
            assert_eq!(record.keyword.as_deref(), Some(key.as_str()));
            assert_eq!(record.label, key);
        }
    }

    #[test]
    fn freeform_mean_tokens_count_toward_the_clone_budget() {
        // mean 8 MiB＋data 4097 件（候補上限）。mean のサニタイズ後長を項ごとに
        // 1 回だけ計算していない場合、8 MiB×4097 の走査で極端に遅くなる規模。
        let mean = "m".repeat(8 * 1024 * 1024);
        let datas: Vec<Vec<u8>> = (0..4097).map(|_| data_atom(1, b"v")).collect();
        let file = mdta_file(&["prompt"], vec![freeform_item(&mean, "n", datas)]);
        crate::av_keys::reset_normalize_calls();
        crate::record::reset_sanitized_len_calls();
        let scan = scan(&file).expect("isobmff");
        // 1 レコードの複製コストは mean 8 MiB＋"namespace=" と label/keyword 2 バイト分。
        assert_eq!(scan.records.len(), 7);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        // 名前あり経路でも keys 項 1 回＋項の name 正規化 1 回のみ。
        assert_eq!(crate::av_keys::normalize_call_count(), 2);
        assert_eq!(crate::record::sanitized_len_call_count(), 1);
    }

    #[test]
    fn user_data_form_selection_prefers_untruncated_and_empty_rules() {
        let a = b"a".as_slice();
        let b = b"b".as_slice();
        let spec_entries = || vec![(0u16, a)];
        let length_entries = || vec![(0u16, b)];
        // 仕様形が truncated、長さ形が正常 → 長さ形。
        let chosen = super::select_user_data_entries(
            Some((spec_entries(), false, true)),
            Some((length_entries(), false, false)),
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, b);
        assert!(!chosen.1);
        // 長さ形が truncated、仕様形が正常 → 仕様形。
        let chosen = super::select_user_data_entries(
            Some((spec_entries(), false, false)),
            Some((length_entries(), false, true)),
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, a);
        assert!(!chosen.1);
        // 両方空を含む場合は仕様形を優先。
        let chosen = super::select_user_data_entries(
            Some((spec_entries(), true, false)),
            Some((length_entries(), true, false)),
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, a);
        // 仕様形だけ空を含む場合は長さ形。
        let chosen = super::select_user_data_entries(
            Some((spec_entries(), true, false)),
            Some((length_entries(), false, false)),
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, b);
        // 長さ形が None なら仕様形（truncated も保持）、仕様形 None なら長さ形。
        let chosen = super::select_user_data_entries(
            Some((spec_entries(), false, true)),
            None,
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, a);
        assert!(chosen.1);
        let chosen = super::select_user_data_entries(
            None,
            Some((length_entries(), false, true)),
        )
        .unwrap();
        assert_eq!(chosen.0[0].1, b);
        assert!(chosen.1);
    }

    #[test]
    fn legacy_udta_many_empty_entries_then_valid_record_is_kept() {
        let mut payload = vec![0u8; 4097 * 4];
        let text = b"final";
        payload.extend_from_slice(&(text.len() as u16).to_be_bytes());
        payload.extend_from_slice(&0x55C4u16.to_be_bytes());
        payload.extend_from_slice(text);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["final"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_exact_records_with_trailing_empty_entries_complete() {
        let mut payload = Vec::new();
        for _ in 0..4096 {
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.extend_from_slice(&0x55C4u16.to_be_bytes());
            payload.push(b'v');
        }
        payload.extend_from_slice(&[0u8; 8]);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_spec_form_empty_entries_then_valid_record_is_kept() {
        // 仕様形（サイズが 4 バイトヘッダを含む）の空エントリ 4097 個＋有効 1 件。
        let mut payload = Vec::new();
        for _ in 0..4097 {
            payload.extend_from_slice(&4u16.to_be_bytes());
            payload.extend_from_slice(&0x55C4u16.to_be_bytes());
        }
        let text = b"final";
        payload.extend_from_slice(&((text.len() + 4) as u16).to_be_bytes());
        payload.extend_from_slice(&0x55C4u16.to_be_bytes());
        payload.extend_from_slice(text);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["final"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_truncated_prefix_with_trailing_empty_entries_stays_limited() {
        let mut payload = Vec::new();
        for _ in 0..4098 {
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.extend_from_slice(&0x55C4u16.to_be_bytes());
            payload.push(b'v');
        }
        payload.extend_from_slice(&[0u8; 16]);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn legacy_udta_truncated_prefix_does_not_validate_remainder() {
        let mut payload = Vec::new();
        for _ in 0..4098 {
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.extend_from_slice(&0x55C4u16.to_be_bytes());
            payload.push(b'v');
        }
        payload.extend_from_slice(&[0xFF]);
        let file = mp4(
            b"qt  ",
            vec![atom(b"moov", &atom(b"udta", &atom(b"\xA9cmt", &payload)))],
        );
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_broken_data_at_limit_prefers_structure_unresolved() {
        let mut datas: Vec<Vec<u8>> = (0..4097).map(|_| data_atom(1, b"v")).collect();
        datas.push(atom(b"data", b"bad"));
        let file = mdta_file(&["prompt"], vec![mdta_item(1, datas)]);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn keys_at_the_limit_are_read() {
        let keys: Vec<String> = (0..4096).map(|index| format!("key{index}")).collect();
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let items = vec![mdta_item(4096, vec![data_atom(1, b"last")])];
        let file = mdta_file(&key_refs, items);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["last"]);
        assert_eq!(scan.records[0].keyword.as_deref(), Some("key4095"));
        assert_eq!(scan.records[0].label, "key4095");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn legacy_udta_block_limit_is_per_atom() {
        let build_payload = |base: usize| -> Vec<u8> {
            let mut payload = Vec::new();
            for index in 0..3000 {
                let text = format!("v{}", base + index);
                let size = (text.len() + 4) as u16;
                payload.extend_from_slice(&size.to_be_bytes());
                payload.extend_from_slice(&0x55C4u16.to_be_bytes());
                payload.extend_from_slice(text.as_bytes());
            }
            payload
        };
        let udta = [
            atom(b"\xA9cmt", &build_payload(0)),
            atom(b"\xA9cmt", &build_payload(3000)),
        ]
        .concat();
        let file = mp4(b"qt  ", vec![atom(b"moov", &atom(b"udta", &udta))]);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(scan.records.len(), 6000);
        assert_eq!(scan.incomplete, None);
        assert_eq!(scan.records[0].keyword.as_deref(), Some("\u{a9}cmt"));
        assert_eq!(scan.records[3000].keyword.as_deref(), Some("\u{a9}cmt"));
        let values = bodies(&scan);
        assert_eq!(values[0], "v0");
        assert_eq!(values[2999], "v2999");
        assert_eq!(values[3000], "v3000");
        assert_eq!(values[5999], "v5999");
    }

    #[test]
    fn depth_at_the_limit_is_read() {
        let meta = iso_meta(vec![
            keys_atom(&["prompt"]),
            ilst(vec![mdta_item(1, vec![data_atom(1, b"kept")])]),
        ]);
        let mut nested = meta;
        for _ in 0..15 {
            nested = atom(b"trak", &nested);
        }
        let file = mp4(b"isom", vec![atom(b"moov", &nested)]);
        let scan = scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn depth_over_the_limit_is_reported_incomplete() {
        let meta = iso_meta(vec![
            keys_atom(&["prompt"]),
            ilst(vec![mdta_item(1, vec![data_atom(1, b"kept")])]),
        ]);
        let mut nested = meta;
        for _ in 0..16 {
            nested = atom(b"trak", &nested);
        }
        let file = mp4(b"isom", vec![atom(b"moov", &nested)]);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn total_record_limit_is_reported_incomplete() {
        // 1つの meta に複数の ilst を置き、ブロック上限（4096）を避けて
        // ファイル全体の上限 16384 に当てる。
        let keys: Vec<String> = (0..4096).map(|index| format!("key{index}")).collect();
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let mut children = vec![keys_atom(&key_refs)];
        for block in 0..5 {
            let items: Vec<Vec<u8>> = (1..=4096)
                .map(|index| {
                    let value = format!("v{}", block * 4096 + (index - 1));
                    mdta_item(index as u32, vec![data_atom(1, value.as_bytes())])
                })
                .collect();
            children.push(ilst(items));
        }
        let file = mp4(
            b"isom",
            vec![atom(b"moov", &atom(b"udta", &iso_meta(children)))],
        );
        let scan = scan(&file).expect("isobmff");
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
    fn depth_limit_is_reported_incomplete() {
        let mut payload = atom(
            b"udta",
            &iso_meta(vec![
                keys_atom(&["prompt"]),
                ilst(vec![mdta_item(1, vec![data_atom(1, b"deep prompt")])]),
            ]),
        );
        for _ in 0..20 {
            payload = atom(b"trak", &payload);
        }
        let file = mp4(b"isom", vec![atom(b"moov", &payload)]);
        let scan = scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn an_atom_walk_that_reaches_the_step_limit_stops_as_incomplete() {
        // 8 バイトの free atom を歩数上限より多く並べる。
        let atoms = MAX_ATOM_STEPS + 1;
        let mut file = ftyp(b"isom");
        file.reserve(atoms * 8);
        for _ in 0..atoms {
            file.extend_from_slice(&8u32.to_be_bytes());
            file.extend_from_slice(b"free");
        }
        let scan = super::scan(&file).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    fn meta_at_exact_block_limit(prompt: &[u8]) -> Vec<u8> {
        // meta atom 全体（ヘッダ 8 バイトを含む）をちょうど 64 MB にする。
        let mut children = vec![0u8; 4];
        children.extend_from_slice(&hdlr());
        children.extend_from_slice(&keys_atom(&["prompt"]));
        children.extend_from_slice(&ilst(vec![mdta_item(
            1,
            vec![data_atom(1, prompt)],
        )]));
        let target_payload = MAX_BLOCK_BYTES - 8;
        let filler_len = target_payload - children.len() - 8;
        children.extend_from_slice(&atom(b"free", &vec![0u8; filler_len]));
        let meta = atom(b"meta", &children);
        assert_eq!(meta.len(), MAX_BLOCK_BYTES);
        meta
    }

    #[test]
    fn meta_block_at_the_block_limit_is_read() {
        let meta = meta_at_exact_block_limit(b"kept");
        let file = mp4(b"isom", vec![atom(b"moov", &atom(b"udta", &meta))]);
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn meta_block_over_the_block_limit_is_skipped_and_siblings_are_kept() {
        // 64 MB 超の meta ブロックはスキップし、後続の meta ブロックは読む。
        let oversized = iso_meta(vec![
            keys_atom(&["prompt"]),
            atom(b"ilst", &vec![0u8; MAX_BLOCK_BYTES]),
        ]);
        assert!(oversized.len() > MAX_BLOCK_BYTES);
        let kept = iso_meta(vec![
            keys_atom(&["prompt"]),
            ilst(vec![mdta_item(1, vec![data_atom(1, b"kept")])]),
        ]);
        let file = mp4(
            b"isom",
            vec![atom(
                b"moov",
                &atom(b"udta", &[oversized, kept].concat()),
            )],
        );
        let scan = super::scan(&file).expect("isobmff");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn ilst_atom_at_the_block_limit_is_read() {
        // ilst 単体の上限判定。ちょうど 64 MB の ilst を直接歩かせる。
        let mut bytes = vec![0u8; MAX_BLOCK_BYTES];
        let item_size = (MAX_BLOCK_BYTES - 8) as u32;
        bytes[8..12].copy_from_slice(&item_size.to_be_bytes());
        bytes[12..16].copy_from_slice(&[0xA9, b'x', b'y', b'z']);
        let child_size = (MAX_BLOCK_BYTES - 16) as u32;
        bytes[16..20].copy_from_slice(&child_size.to_be_bytes());
        bytes[20..24].copy_from_slice(b"free");
        let atom = super::Atom {
            kind: *b"ilst",
            start: 0,
            header_len: 8,
            end: MAX_BLOCK_BYTES,
            payload: &bytes[8..],
            size_zero: false,
        };
        let mut walker = super::Walker::new(&bytes);
        walker.handle_ilst(&atom);
        assert!(walker.incomplete.is_none());
    }

    #[test]
    fn ilst_atom_over_the_block_limit_is_skipped() {
        // ilst 単体で 64 MB を 1 バイト超える場合も、そのブロックを打ち切る。
        let bytes = Vec::new();
        let atom = super::Atom {
            kind: *b"ilst",
            start: 0,
            header_len: 8,
            end: MAX_BLOCK_BYTES + 1,
            payload: &[],
            size_zero: false,
        };
        let mut walker = super::Walker::new(&bytes);
        walker.handle_ilst(&atom);
        assert!(walker.records.is_empty());
        assert_eq!(walker.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn fallback_candidate_limit_is_respected() {
        // moov 候補は最大 16 件。子 atom を持たない不正な候補が 16 件先にあると
        // 本物の moov には届かず、フォールバック失敗で終わる。
        let real = atom(
            b"moov",
            &atom(
                b"udta",
                &iso_meta(vec![
                    keys_atom(&["prompt"]),
                    ilst(vec![mdta_item(1, vec![data_atom(1, b"fallback prompt")])]),
                ]),
            ),
        );
        let build = |decoys: usize| {
            let mut file = ftyp(b"isom");
            // トップレベルウォークを壊す（サイズ不正の atom）。
            file.extend_from_slice(&4u32.to_be_bytes());
            file.extend_from_slice(b"junk");
            for _ in 0..decoys {
                // 子を持たない moov は候補として棄却される。
                file.extend_from_slice(&atom(b"moov", b""));
            }
            file.extend_from_slice(&real);
            file
        };

        let scan = super::scan(&build(16)).expect("isobmff");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::FallbackNotFound)
        );

        let scan = super::scan(&build(15)).expect("isobmff");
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
    fn truncated_inputs_never_panic() {
        let file = mdta_file(
            &["prompt"],
            vec![mdta_item(1, vec![data_atom(1, b"a prompt")])],
        );
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let mut random = ftyp(b"isom");
        random.extend_from_slice(&garbage);
        let _ = scan(&random);
    }
}
