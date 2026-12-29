//! ID3v2 のフレーム走査（仕様書 §6.4.4）。
//!
//! 対象は 2.4 / 2.3 / 2.2。タグヘッダのサイズは全版 synchsafe、フレームサイズは
//! 2.2 が3バイト通常バイナリ、2.3 が4バイト通常バイナリ、2.4 が4バイト synchsafe。
//! 2.4 でフレーム ID が妥当でなくなった場合は、非準拠タガーの通常バイナリ書きを
//! 疑ってタグ全体を読み直す復旧経路を1回だけ試す。
//!
//! MP3 本体はタグを読むだけで、音声フレームには触れない。WAV / AIFF の
//! `id3 `／`ID3 ` チャンクからも同じ [`scan`] を呼べる。

use std::borrow::Cow;
use std::io::Read;

use flate2::read::ZlibDecoder;

use crate::av_keys;
use crate::extract::{merge_incomplete, ScanIncompleteReason};
use crate::record::{CloneBudget, DetailTokens, RecordView, Source};

/// メタデータブロック1個の上限（タグ全体）。§6.4.0。
pub(crate) const MAX_TAG_BYTES: usize = 64 * 1024 * 1024;
/// 単一タグ値の上限（解凍後の値もここに収める）。§6.4.0。
pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
pub(crate) const MAX_RECORDS_PER_BLOCK: usize = 4096;

const HEADER_LEN: usize = 10;
const FOOTER_MAGIC: &[u8; 3] = b"3DI";

/// ID3v2 の走査結果。
pub struct Id3Scan {
    pub records: Vec<RecordView<'static>>,
    pub incomplete: Option<ScanIncompleteReason>,
}

/// `ID3` で始まるタグの総バイト長（10バイトヘッダとフッタを含む）。
///
/// サイズ欄はヘッダを含まずフッタを含むため、総長は `10 + size`。
/// サイズ欄が不正（synchsafe でない）場合は None。
pub fn tag_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < HEADER_LEN || &bytes[0..3] != b"ID3" {
        return None;
    }
    let size = synchsafe(&bytes[6..10])?;
    // サイズはヘッダを含まず、フッタ（ある場合）を含む。
    HEADER_LEN.checked_add(size)
}

/// `ID3` で始まるか（サイズ欄の妥当性は問わない）。
pub fn starts_with_tag(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && &bytes[0..3] == b"ID3"
}

/// MP3 のフレーム同期（先頭 0xFF＋次バイトの上位3ビットが全て 1）とヘッダの
/// 妥当性から MP3 と判定できるか（仕様書 §6.4.6）。
pub fn looks_like_mpeg_audio(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..4) else {
        return false;
    };
    if header[0] != 0xFF || header[1] & 0xE0 != 0xE0 {
        return false;
    }
    let version = (header[1] >> 3) & 0x03;
    let layer = (header[1] >> 1) & 0x03;
    let bitrate = header[2] >> 4;
    let sampling_rate = (header[2] >> 2) & 0x03;
    // version 01 と layer 00 は予約、bitrate 0000／1111 と sampling rate 11 も不正。
    version != 0x01 && layer != 0x00 && bitrate != 0x00 && bitrate != 0x0F && sampling_rate != 0x03
}

/// `ID3` で始まるタグを走査する。`bytes` はタグの先頭から（末尾はタグ内でよい）。
///
/// WAV / AIFF の `id3 `／`ID3 ` チャンクの中身もこの関数へ渡せる。
pub fn scan(bytes: &[u8]) -> Id3Scan {
    let mut budget = CloneBudget::new();
    scan_with_budget(bytes, &mut budget)
}

/// 同一ファイル内の複数タグ（RIFF/AIFF の複数 `id3 ` チャンク、MP3 の先頭＋末尾等）で
/// レコード複製予算を共有するための内部入口。
pub(crate) fn scan_with_budget(bytes: &[u8], budget: &mut CloneBudget) -> Id3Scan {
    let mut out = Id3Scan {
        records: Vec::new(),
        incomplete: None,
    };
    let Some(total_len) = tag_len(bytes) else {
        out.incomplete = Some(ScanIncompleteReason::StructureUnresolved);
        return out;
    };
    let declared_size = total_len.saturating_sub(HEADER_LEN);
    // メタデータブロック上限は ID3 タグ全体（10 バイトのヘッダを含む）で判定する。
    if HEADER_LEN.saturating_add(declared_size) > MAX_TAG_BYTES {
        out.incomplete = Some(ScanIncompleteReason::LimitReached);
        return out;
    }
    let tag_end = HEADER_LEN.saturating_add(declared_size).min(bytes.len());
    if HEADER_LEN.saturating_add(declared_size) > bytes.len() {
        // タグが入力の末尾を超えている。読める範囲だけ読む。
        out.incomplete = Some(ScanIncompleteReason::StructureUnresolved);
    }
    let mut payload_end = tag_end;
    // 2.4 のフッタはタグ範囲の計算にだけ使い、フレーム列からは外す。
    if bytes[3] == 4
        && bytes[5] & 0x10 != 0
        && tag_end >= HEADER_LEN + 10
        && &bytes[tag_end - 10..tag_end - 7] == FOOTER_MAGIC
    {
        payload_end = tag_end - 10;
    }
    scan_tag(&bytes[HEADER_LEN..payload_end], bytes[3], bytes[5], &mut out, budget);
    out
}

/// MP3 ファイルのメタデータを走査する（先頭のタグと末尾フッタ配置のタグ）。
///
/// 音声フレームには触れない。
pub fn scan_mp3(bytes: &[u8]) -> Id3Scan {
    let mut out = Id3Scan {
        records: Vec::new(),
        incomplete: None,
    };
    let mut budget = CloneBudget::new();
    if starts_with_tag(bytes) {
        let tag = scan_with_budget(bytes, &mut budget);
        out.records.extend(tag.records);
        out.incomplete = merge_incomplete(out.incomplete, tag.incomplete);
    }
    // 末尾のフッタ（`3DI`）を見た場合だけ、直前のタグをもう1つ読む。
    // 求めた開始位置が先頭タグの範囲内なら、同じタグを二重に読まない。
    if let Some(start) = tail_tag_start(bytes) {
        let leading_end = tag_len(bytes).unwrap_or(0);
        if start >= leading_end {
            let tag = scan_with_budget(&bytes[start..], &mut budget);
            out.records.extend(tag.records);
            out.incomplete = merge_incomplete(out.incomplete, tag.incomplete);
        }
    }
    out
}

/// ファイル末尾のフッタ（`3DI`）からタグの先頭位置を求める。
fn tail_tag_start(bytes: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let footer = bytes.get(len.checked_sub(HEADER_LEN)?..)?;
    if &footer[0..3] != FOOTER_MAGIC {
        return None;
    }
    let size = synchsafe(&footer[6..10])?;
    // サイズはヘッダを含まず、フッタを含む。
    let start = len.checked_sub(HEADER_LEN.checked_add(size)?)?;
    (bytes.get(start..start.checked_add(3)?)? == b"ID3").then_some(start)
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

fn scan_tag(raw: &[u8], major: u8, flags: u8, out: &mut Id3Scan, budget: &mut CloneBudget) {
    // 2.2 のタグヘッダ圧縮フラグ（bit 6）は圧縮方式が未定義のため読まない。
    if major == 2 && flags & 0x40 != 0 {
        out.incomplete = merge_incomplete(
            out.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved),
        );
        return;
    }

    let tag_unsynchronised = flags & 0x80 != 0;
    // 2.2 / 2.3 の非同期化はタグ全体、2.4 はフレーム単位で戻す。
    let whole = tag_unsynchronised && major < 4;
    let decoded_storage;
    let payload: &[u8] = if whole {
        decoded_storage = remove_unsynchronisation(raw);
        &decoded_storage
    } else {
        raw
    };

    let Some(cursor) = frames_start(payload, major, flags) else {
        out.incomplete = merge_incomplete(
            out.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved),
        );
        return;
    };

    // 2.4 のフレーム単位非同期化は各フレームのデータで戻す。
    let per_frame_unsync = major == 4 && tag_unsynchronised;
    let mut records = Vec::new();
    let mut first_budget = *budget;
    let first = walk_frames(
        payload,
        cursor,
        major,
        per_frame_unsync,
        false,
        &mut records,
        &mut first_budget,
    );
    // 2.4 でフレーム ID が妥当でなくなった場合は、通常バイナリ書きのタグを疑って
    // タグ全体を読み直す（1回だけ）。読み直しで実際に多くのフレームが取れたときだけ
    // 採用する。
    if major == 4 && first.result == Err(ScanIncompleteReason::StructureUnresolved) {
        let mut retry = Vec::new();
        let mut retry_budget = *budget;
        let retried = walk_frames(
            payload,
            cursor,
            major,
            per_frame_unsync,
            true,
            &mut retry,
            &mut retry_budget,
        );
        // 2.4 の読み直しは第一歩行が失敗したときだけ走るため、フレーム数が同数でも
        // レコード数（複数値の分割数）が増えるなら採用する。
        if retried.result.is_ok()
            && (retried.frames > first.frames
                || (retried.frames == first.frames && retry.len() > records.len()))
        {
            // 復旧経路（読み直し）で回収したため、未完として返す（§6.4.6）。
            *budget = retry_budget;
            out.records.extend(retry);
            out.incomplete = merge_incomplete(
                out.incomplete,
                Some(ScanIncompleteReason::StructureUnresolved),
            );
            return;
        }
    }
    // 2.2 / 2.3 のタグ全体非同期化で、フレームサイズが格納長（非同期化後）で
    // 書かれたタグを再同期する（1回だけ、証拠ゲート付き）。タグ全体を戻した列では
    // 宣言サイズが実際のフレーム長より長くなり、フレームの切れ目がずれる。
    // 再同期は「第一歩行が失敗した」または「第一歩行がパディング（0 バイト）で止まり、
    // その後に非 0 バイトが残る（準拠タグのパディングは末尾まで全 0 なので誤着地の
    // 証拠）」場合に限り試す。末尾までちょうど歩けた Ok は準拠タグと区別が付かず、
    // 本文末尾がフレーム様バイト列の準拠タグを壊すため救済しない（飲み込みは諦める）。
    // 採用は格納バイト列の歩行が成功し、フレーム数が第一歩行より多いときだけ
    // （比較はレコード数ではなくフレーム数。TXXX の複数値などでレコード数が膨らんでも
    // 比較が壊れない）。
    let mut mislanded = false;
    if whole {
        mislanded = first.stopped_at_padding
            && payload[first.end..].iter().any(|byte| *byte != 0);
        if first.result.is_err() || mislanded {
            if let Some(stored_cursor) = frames_start(raw, major, flags) {
                let mut retry = Vec::new();
                let mut retry_budget = *budget;
                let retried = walk_frames(
                    raw,
                    stored_cursor,
                    major,
                    true,
                    false,
                    &mut retry,
                    &mut retry_budget,
                );
                // 格納側にも対称の誤着地条件を課す。格納側がパディングで止まった
                // 場合は残りが全 0 のときだけ採用し、非 0 バイトが残るなら格納側の
                // 解釈も誤着地なので採用しない。末尾までちょうど歩けた場合は従来どおり
                // 採用する。
                let stored_mislanded = retried.stopped_at_padding
                    && raw[retried.end..].iter().any(|byte| *byte != 0);
                if retried.result.is_ok() && !stored_mislanded && retried.frames > first.frames {
                    // 復旧経路（格納長での読み直し）で回収したため、未完として返す。
                    *budget = retry_budget;
                    out.records.extend(retry);
                    out.incomplete = merge_incomplete(
                        out.incomplete,
                        Some(ScanIncompleteReason::StructureUnresolved),
                    );
                    return;
                }
            }
        }
    }
    *budget = first_budget;
    out.records.extend(records);
    let mut reason = first.result.err();
    if mislanded {
        // 誤着地の証拠があるのに格納長側で回収できなかった場合も、構造は未解決。
        reason = merge_incomplete(reason, Some(ScanIncompleteReason::StructureUnresolved));
    }
    // フレーム単位の未完（圧縮上限・zlib 破損・DLI 不正・キー複製上限）。
    reason = merge_incomplete(reason, first.frame_incomplete);
    if let Some(reason) = reason {
        out.incomplete = merge_incomplete(out.incomplete, Some(reason));
    }
}

/// フレーム列の開始位置（拡張ヘッダの読み飛ばし後）を返す。
///
/// 2.3 は「サイズ4バイト＋宣言サイズ（サイズ欄を含まない）」、
/// 2.4 は「宣言サイズ（synchsafe。ヘッダ全体を含む）」。
fn frames_start(buf: &[u8], major: u8, flags: u8) -> Option<usize> {
    let mut cursor = 0usize;
    if flags & 0x40 != 0 {
        match major {
            3 => {
                let size_bytes = buf.get(0..4)?;
                let size = u32::from_be_bytes(size_bytes.try_into().ok()?) as usize;
                cursor = 4usize.saturating_add(size);
            }
            4 => {
                let size = buf.get(0..4).and_then(synchsafe)?;
                cursor = size;
            }
            _ => {}
        }
        if cursor > buf.len() {
            return None;
        }
    }
    Some(cursor)
}

/// フレーム列の歩行結果。
struct WalkOutcome {
    /// 歩けたフレーム数。
    frames: usize,
    /// 歩行を止めた位置（パディング位置または終端、失敗位置）。
    end: usize,
    /// パディング（0 バイト）で止まったか。false のときは `end` が終端
    /// （`result` が Ok）または失敗位置（`result` が Err）。
    stopped_at_padding: bool,
    result: Result<(), ScanIncompleteReason>,
    /// フレーム単位の失敗で立てた未完理由（記録は残して歩行を続ける）。
    frame_incomplete: Option<ScanIncompleteReason>,
}

/// フレーム列を歩く。
///
/// `unsync_frame` は各フレームのデータで非同期化を戻すか（2.4 のフレーム単位、
/// および 2.2 / 2.3 の格納長再同期）。`plain_sizes` は 2.4 でフレームサイズを
/// 通常バイナリとして読む。
///
/// 再同期の採用判定はレコード数ではなくフレーム数で比べる（1 フレームが複数レコードを
/// 持つタグでも比較が壊れない）。終了位置と終了種別は証拠ゲートの判定に使う。
#[allow(clippy::too_many_arguments)]
fn walk_frames(
    payload: &[u8],
    mut cursor: usize,
    major: u8,
    unsync_frame: bool,
    plain_sizes: bool,
    records: &mut Vec<RecordView<'static>>,
    budget: &mut CloneBudget,
) -> WalkOutcome {
    let mut frames = 0usize;
    let mut frame_incomplete: Option<ScanIncompleteReason> = None;
    while cursor < payload.len() {
        // パディング（全 0）はタグの終端。上限判定より先に判定する
        // （4096 件ちょうど＋パディングを上限超過と誤認しない）。
        if payload[cursor] == 0 {
            return WalkOutcome {
                frames,
                end: cursor,
                stopped_at_padding: true,
                result: Ok(()),
                frame_incomplete,
            };
        }
        let Some(frame) = read_frame(payload, cursor, major, plain_sizes) else {
            return WalkOutcome {
                frames,
                end: cursor,
                stopped_at_padding: false,
                result: Err(ScanIncompleteReason::StructureUnresolved),
                frame_incomplete,
            };
        };
        cursor = frame.end;
        frames += 1;
        // 残り枠までしか生成・課金しない（超過は truncated フラグで検出し、
        // 破棄するレコードの複製や予算消費を行わない）。
        let remaining = MAX_RECORDS_PER_BLOCK - records.len();
        let (frame_records, frame_reason, count_truncated) =
            frame_records(&frame, major, unsync_frame, remaining, budget);
        frame_incomplete = merge_incomplete(frame_incomplete, frame_reason);
        records.extend(frame_records);
        if count_truncated {
            return WalkOutcome {
                frames,
                end: cursor,
                stopped_at_padding: false,
                result: Err(ScanIncompleteReason::LimitReached),
                frame_incomplete,
            };
        }
    }
    WalkOutcome {
        frames,
        end: cursor,
        stopped_at_padding: false,
        result: Ok(()),
        frame_incomplete,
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

/// フレーム本文の解凍失敗。
enum InflateError {
    /// 解凍後が上限を超えた（上限打ち切り）。
    LimitReached,
    /// zlib ストリームとして壊れている。
    InvalidData,
}

/// zlib 圧縮されたフレーム本文を解凍する。
fn inflate_frame(data: &[u8], limit: usize) -> Result<Vec<u8>, InflateError> {
    let mut decoder = ZlibDecoder::new(data).take(limit as u64 + 1);
    let mut output = Vec::new();
    decoder
        .read_to_end(&mut output)
        .map_err(|_| InflateError::InvalidData)?;
    if output.len() <= limit {
        Ok(output)
    } else {
        Err(InflateError::LimitReached)
    }
}

struct Frame {
    id: [u8; 4],
    /// 格納されている本文（フレームヘッダの追加フィールドを含む）。
    data: Vec<u8>,
    format_flags: u8,
    end: usize,
}

fn read_frame(payload: &[u8], cursor: usize, major: u8, plain_sizes: bool) -> Option<Frame> {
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
    } else if major == 3 || plain_sizes {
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

fn frame_label(id: [u8; 4]) -> String {
    canonical_key(&id)
        .and_then(av_keys::lookup)
        .map_or_else(|| "ID3v2 Frame".to_owned(), |entry| entry.label.to_owned())
}

fn budgeted_presence(
    keyword: String,
    tokens: DetailTokens,
    budget: &mut CloneBudget,
    reason: Option<ScanIncompleteReason>,
    max_values: usize,
) -> (Vec<RecordView<'static>>, Option<ScanIncompleteReason>, bool) {
    if max_values == 0 {
        return (Vec::new(), reason, true);
    }
    let cost = "ID3v2 Frame"
        .len()
        .saturating_add(keyword.len())
        .saturating_add(tokens.byte_len());
    if budget.try_charge(cost) {
        (
            vec![record_for("ID3v2 Frame", keyword, String::new(), tokens)],
            reason,
            false,
        )
    } else {
        (
            Vec::new(),
            merge_incomplete(reason, Some(ScanIncompleteReason::LimitReached)),
            false,
        )
    }
}

/// 1フレーム分のレコード（2.4 の複数値は値ごとに別レコード）と、フレーム単位で
/// 立てる未完理由（圧縮フレームの上限超過・zlib 破損・DLI 不正・キー複製上限。
/// 記録は存在レコードとして残す）。
fn frame_records(
    frame: &Frame,
    major: u8,
    unsync_frame: bool,
    max_values: usize,
    budget: &mut CloneBudget,
) -> (Vec<RecordView<'static>>, Option<ScanIncompleteReason>, bool) {
    let id = normalized_id(frame.id);
    let keyword = frame_keyword(frame.id);
    let mut tokens = DetailTokens::new();
    // 2.4 のフレーム単位非同期化は追加フィールドを含むデータ全体にかかっている。
    // 借用で済む経路（非同期化なし）はコピーしない。
    let decoded_storage;
    let stored: &[u8] = if unsync_frame {
        decoded_storage = remove_unsynchronisation(&frame.data);
        &decoded_storage
    } else {
        &frame.data
    };

    // 暗号化フレームは存在のみ（本文は復号できない）。2.4 で DLI が併用される
    // 場合は DLI の妥当性だけ確認し、不正なら構造未解決を立てる。
    let encrypted = match major {
        3 => frame.format_flags & 0x40 != 0,
        4 => frame.format_flags & 0x04 != 0,
        _ => false,
    };
    if encrypted {
        let mut reason = None;
        if major == 4 && frame.format_flags & 0x01 != 0 {
            let offset = usize::from(frame.format_flags & 0x40 != 0)
                + usize::from(frame.format_flags & 0x04 != 0);
            if stored.get(offset..offset + 4).and_then(synchsafe).is_none() {
                reason = Some(ScanIncompleteReason::StructureUnresolved);
            }
        }
        tokens.push_number("bytes", frame.data.len() as u64);
        return budgeted_presence(keyword, tokens, budget, reason, max_values);
    }
    let compressed = match major {
        3 => frame.format_flags & 0x80 != 0,
        4 => frame.format_flags & 0x08 != 0,
        _ => false,
    };
    // 追加フィールドの並びは版で異なる（§6.4.4）。grouping の 1 バイトは種類を
    // 問わず読み飛ばす。
    let (payload_slice, declared_uncompressed, fields_incomplete) = match major {
        3 => {
            let (payload, declared) = skip_v23_fields(stored, frame.format_flags, &mut tokens);
            (payload, declared, None)
        }
        4 => skip_v24_fields(stored, frame.format_flags, &mut tokens),
        _ => (stored, None, None),
    };
    let inflated_storage: Vec<u8>;
    let data: &[u8] = if compressed {
        let limit = MAX_VALUE_BYTES;
        // §6.4.4: 宣言解凍後サイズも上限確認に使う（宣言だけ上限超なら解凍しない）。
        if declared_uncompressed.is_some_and(|value| value > limit as u64) {
            tokens.push_number("bytes", payload_slice.len() as u64);
            tokens.push_token("compressed");
            return budgeted_presence(
                keyword,
                tokens,
                budget,
                fields_incomplete.or(Some(ScanIncompleteReason::LimitReached)),
                max_values,
            );
        }
        match inflate_frame(payload_slice, limit) {
            Ok(inflated) => {
                inflated_storage = inflated;
                &inflated_storage
            }
            Err(InflateError::LimitReached) => {
                tokens.push_number("bytes", payload_slice.len() as u64);
                tokens.push_token("compressed");
                return budgeted_presence(
                    keyword,
                    tokens,
                    budget,
                    fields_incomplete.or(Some(ScanIncompleteReason::LimitReached)),
                    max_values,
                );
            }
            Err(InflateError::InvalidData) => {
                tokens.push_number("bytes", payload_slice.len() as u64);
                tokens.push_token("compressed");
                return budgeted_presence(
                    keyword,
                    tokens,
                    budget,
                    fields_incomplete.or(Some(ScanIncompleteReason::StructureUnresolved)),
                    max_values,
                );
            }
        }
    } else {
        payload_slice
    };

    if max_values == 0 {
        // ブロック件数上限で追加できない。本文の復号は行わず上限超過だけを伝える。
        return (Vec::new(), fields_incomplete, true);
    }
    let (decoded, decode_truncated) = decode_body(id, data, major, max_values);
    let mut all = DetailTokens::new();
    all.extend(tokens);
    if let Some(extra) = decoded.tokens {
        all.extend(extra);
    }
    let keyword = decoded.keyword.unwrap_or(keyword);
    // 値ごとに label/keyword を複製するため、複製総バイト数にも上限を設ける
    // （長い description の複数値フレームで無制限に増やさない）。
    let per_record_cost = decoded
        .label
        .len()
        .saturating_add(keyword.len())
        .saturating_add(all.byte_len());
    let mut budget_truncated = false;
    let mut records = Vec::new();
    for body in decoded.bodies {
        // ファイル内 ID3 タグ全体の複製予算（label/keyword と detail トークンを算入）。
        if !budget.try_charge(per_record_cost) {
            budget_truncated = true;
            break;
        }
        records.push(record_for_owned(
            decoded.label.clone(),
            keyword.clone(),
            body,
            all.clone(),
        ));
    }
    let reason = fields_incomplete.or(if budget_truncated {
        Some(ScanIncompleteReason::LimitReached)
    } else {
        None
    });
    // 予算棄却で途中終了した場合は残り枠を使い切っていないため、走査全体を
    // 打ち切らない（後続フレームの構造検証と安いレコードを継続する）。
    let count_truncated = decode_truncated && !budget_truncated;
    (records, reason, count_truncated)
}

/// 復号した1フレーム分。
struct Decoded {
    label: String,
    /// 本文。2.4 の複数値は値ごとに 1 要素。
    bodies: Vec<String>,
    /// フレーム ID ではなくキー名を持つフレーム（TXXX / WXXX）のキー。
    keyword: Option<String>,
    tokens: Option<DetailTokens>,
    /// 値が上限を超えて打ち切られたか。
    truncated: bool,
}

fn decode_body(
    id: [u8; 4],
    data: &[u8],
    major: u8,
    max_values: usize,
) -> (Decoded, bool) {
    let binary = |tokens: DetailTokens| Decoded {
        label: "ID3v2 Frame".to_owned(),
        bodies: vec![String::new()],
        keyword: None,
        tokens: Some(tokens),
        truncated: false,
    };
    let Some(&encoding) = data.first() else {
        let mut tokens = DetailTokens::new();
        tokens.push_number("bytes", data.len() as u64);
        return (binary(tokens), false);
    };
    let rest = data.get(1..).unwrap_or_default();
    let decoded = match &id {
        b"TXXX" => {
            let (description, value) = split_nul(rest, encoding);
            let description = decode_with(description, encoding);
            let value = decode_with(value, encoding);
            let label = av_keys::lookup(&description)
                .map_or_else(|| description.clone(), |entry| entry.label.to_owned());
            let (bodies, truncated) = split_values(&value, max_values);
            Decoded {
                label,
                bodies,
                keyword: Some(description),
                tokens: None,
                truncated,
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
                bodies: vec![latin1(url)],
                keyword: Some(description),
                tokens: None,
                truncated: false,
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
                bodies: vec![value],
                keyword: None,
                tokens: Some(tokens),
                truncated: false,
            }
        }
        b"PRIV" => {
            let (owner, _) = split_nul(data, 0);
            let mut tokens = DetailTokens::new();
            tokens.push_value("owner", &latin1(owner));
            tokens.push_number("bytes", data.len() as u64);
            Decoded {
                label: "ID3v2 PRIV".to_owned(),
                bodies: vec![String::new()],
                keyword: None,
                tokens: Some(tokens),
                truncated: false,
            }
        }
        b"APIC" | b"GEOB" => {
            let mut tokens = DetailTokens::new();
            tokens.push_number("bytes", data.len() as u64);
            Decoded {
                label: format!("ID3v2 {}", String::from_utf8_lossy(&id)),
                bodies: vec![String::new()],
                keyword: None,
                tokens: Some(tokens),
                truncated: false,
            }
        }
        _ if id[0] == b'T' => {
            // テキストフレーム。先頭のエンコーディングバイトで復号する。
            let body = decode_with(rest, encoding);
            let (bodies, truncated) = if major == 4 {
                // 2.4 の複数値（NUL 区切り）は値ごとに別レコードにする。
                split_values(&body, max_values)
            } else {
                (vec![body.trim_end_matches('\0').to_owned()], false)
            };
            Decoded {
                label: frame_label(id),
                bodies,
                keyword: None,
                tokens: None,
                truncated,
            }
        }
        _ if id[0] == b'W' => {
            // WXXX 以外の W 系は本文全体が Latin-1 の URL。
            Decoded {
                label: "ID3v2 URL".to_owned(),
                bodies: vec![latin1(data)],
                keyword: None,
                tokens: None,
                truncated: false,
            }
        }
        _ => {
            let mut tokens = DetailTokens::new();
            tokens.push_number("bytes", data.len() as u64);
            binary(tokens)
        }
    };
    let truncated = decoded.truncated;
    (decoded, truncated)
}

/// NUL 区切りの複数値を分ける。空の値だけの場合は空文字1件を返す。
///
/// 生成は `max_values` 件で打ち切り、超過があるかを返す。値を全件生成してから
/// 上限判定すると、圧縮フレーム 1 個で大量のレコードを一時生成してしまうため。
fn split_values(body: &str, max_values: usize) -> (Vec<String>, bool) {
    let mut values = Vec::new();
    let mut truncated = false;
    for part in body.split('\0').filter(|value| !value.is_empty()) {
        if values.len() >= max_values {
            truncated = true;
            break;
        }
        values.push(part.to_owned());
    }
    if values.is_empty() {
        if truncated || max_values == 0 {
            return (Vec::new(), true);
        }
        return (vec![String::new()], false);
    }
    (values, truncated)
}

fn record_for(
    label: &str,
    keyword: String,
    body: String,
    tokens: DetailTokens,
) -> RecordView<'static> {
    record_for_owned(label.to_owned(), keyword, body, tokens)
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
fn skip_v23_fields<'a>(
    data: &'a [u8],
    flags: u8,
    tokens: &mut DetailTokens,
) -> (&'a [u8], Option<u64>) {
    let mut cursor = 0usize;
    let mut declared_uncompressed = None;
    if flags & 0x80 != 0 {
        if let Some(size) = data.get(0..4) {
            let value = u32::from_be_bytes(size.try_into().expect("4 bytes")) as u64;
            tokens.push_number("uncompressed-bytes", value);
            declared_uncompressed = Some(value);
        }
        cursor += 4;
    }
    if flags & 0x40 != 0 {
        cursor += 1;
    }
    if flags & 0x20 != 0 {
        cursor += 1;
    }
    (data.get(cursor..).unwrap_or_default(), declared_uncompressed)
}

/// 2.4 の追加フィールドを読み飛ばす（グループ ID→暗号化方式→ Data Length Indicator）。
fn skip_v24_fields<'a>(
    data: &'a [u8],
    flags: u8,
    tokens: &mut DetailTokens,
) -> (&'a [u8], Option<u64>, Option<ScanIncompleteReason>) {
    let mut cursor = 0usize;
    let mut declared_uncompressed = None;
    let mut incomplete = None;
    if flags & 0x40 != 0 {
        cursor += 1;
    }
    if flags & 0x04 != 0 {
        cursor += 1;
    }
    if flags & 0x01 != 0 {
        match data.get(cursor..cursor + 4).and_then(synchsafe) {
            Some(size) => {
                tokens.push_number("uncompressed-bytes", size as u64);
                declared_uncompressed = Some(size as u64);
            }
            // DLI の synchsafe が不正（高位ビット）または 4 バイトに満たない。
            // 追加フィールドが壊れているため構造未解決とする。
            None => incomplete = Some(ScanIncompleteReason::StructureUnresolved),
        }
        cursor += 4;
    }
    (
        data.get(cursor..).unwrap_or_default(),
        declared_uncompressed,
        incomplete,
    )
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
    if bytes.len() % 2 == 1 {
        // 末尾の余りバイトは捨てずに置換文字として残す（§6.4.0 の lossy 復号）。
        output.push('\u{FFFD}');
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
    use super::{
        looks_like_mpeg_audio, scan, scan_mp3, scan_with_budget, split_values, tag_len, Id3Scan,
        MAX_TAG_BYTES, MAX_VALUE_BYTES,
    };
    use crate::extract::ScanIncompleteReason;
    use crate::record::{CloneBudget, Source};
    use std::io::Write;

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

    fn keywords(scan: &Id3Scan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.keyword.as_deref())
            .collect()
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
    fn v24_multiple_values_become_separate_records() {
        let mut payload = vec![3u8];
        payload.extend_from_slice(b"first\0second\0third");
        let frames = frame_v24(b"TPE1", 0, &payload);
        let scan = scan(&tag(4, 0, &frames));
        assert_eq!(bodies(&scan), ["first", "second", "third"]);
        assert_eq!(scan.records.len(), 3);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v23_text_values_are_not_split_on_nul() {
        let mut payload = vec![0u8];
        payload.extend_from_slice(b"one\0two");
        let frames = frame_v23(b"TPE1", 0, &payload);
        let scan = scan(&tag(3, 0, &frames));
        // 2.3 は複数値の規則が無いため 1 レコード（末尾の NUL だけ落とす）。
        assert_eq!(scan.records.len(), 1);
    }

    #[test]
    fn v24_non_conforming_plain_frame_sizes_are_retried() {
        // 2.4 タグだがフレームサイズを通常バイナリで書いている。128 バイト以上の
        // フレームでないと synchsafe と通常バイナリの差が出ない。
        let long = "n".repeat(200);
        let mut frame = b"TIT2".to_vec();
        let payload = text(3, long.as_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&payload);
        let scan = scan(&tag(4, 0, &frame));
        assert_eq!(bodies(&scan), [long.as_str()]);
        // 読み直し（復旧経路）で回収したため未完。
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn compressed_frame_is_inflated_before_decoding() {
        // 2.3 の圧縮フレーム（解凍後サイズ4バイト＋zlib）。
        let payload = text(3, b"compressed prompt");
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&payload).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut frame_payload = (payload.len() as u32).to_be_bytes().to_vec();
        frame_payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TIT2", 0x80, &frame_payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&scan), ["compressed prompt"]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("uncompressed-bytes=18"));
    }

    #[test]
    fn broken_compressed_frame_keeps_a_presence_record() {
        let mut frame_payload = (64u32).to_be_bytes().to_vec();
        frame_payload.extend_from_slice(b"not zlib at all");
        let frame = frame_v23(b"TIT2", 0x80, &frame_payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&scan), [""]);
        let detail = scan.records[0].detail.as_deref().unwrap_or_default();
        assert_eq!(
            detail.split(';').collect::<Vec<_>>(),
            ["uncompressed-bytes=64", "bytes=15", "compressed"]
        );
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn grouping_byte_is_skipped_before_the_body() {
        // 2.3 の grouping フラグ（0x20）: 先頭 1 バイトがグループ ID。
        let mut frame_payload = vec![0x42u8];
        frame_payload.extend_from_slice(&text(3, b"grouped title"));
        let frame = frame_v23(b"TIT2", 0x20, &frame_payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&scan), ["grouped title"]);
    }

    #[test]
    fn v24_grouping_and_dli_fields_are_skipped() {
        // 2.4 の grouping（0x40）＋ DLI（0x01）。
        let payload = text(3, b"v24 grouped");
        let mut frame_payload = vec![0x07u8];
        frame_payload.extend_from_slice(&synchsafe(payload.len()));
        frame_payload.extend_from_slice(&payload);
        let frame = frame_v24(b"TIT2", 0x41, &frame_payload);
        let scan = scan(&tag(4, 0, &frame));
        assert_eq!(bodies(&scan), ["v24 grouped"]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("uncompressed-bytes=12"));
    }

    #[test]
    fn encrypted_frame_reports_presence_only() {
        let frame = frame_v23(b"TIT2", 0x40, b"ciphertext");
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&scan), [""]);
        assert_eq!(scan.records[0].detail.as_deref(), Some("bytes=10"));
    }

    #[test]
    fn extended_headers_are_skipped_per_version() {
        // 2.3: サイズ4バイト＋宣言サイズ（サイズ欄を含まない）。
        let mut payload = 6u32.to_be_bytes().to_vec();
        payload.extend_from_slice(&[0u8; 6]);
        let mut frames = payload;
        frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"after extended")));
        let v23_scan = scan(&tag(3, 0x40, &frames));
        assert_eq!(bodies(&v23_scan), ["after extended"]);

        // 2.4: 宣言サイズ（ヘッダ全体を含む synchsafe）。
        let mut payload = synchsafe(6).to_vec();
        payload.extend_from_slice(&[0u8; 2]);
        let mut frames = payload;
        frames.extend_from_slice(&frame_v24(b"TIT2", 0, &text(3, b"after v24 extended")));
        let v24_scan = scan(&tag(4, 0x40, &frames));
        assert_eq!(bodies(&v24_scan), ["after v24 extended"]);
    }

    #[test]
    fn unsynchronisation_is_reversed_for_whole_tags_in_v23() {
        // タグ全体の非同期化: 0xFF 0x00 を 0xFF に戻してからフレームを歩く。
        // 格納は [0x00, 0xFF, 0x00]、戻すと [0x00, 0xFF]（Latin-1 の 0xFF）。
        let mut frame = b"TIT2".to_vec();
        frame.extend_from_slice(&2u32.to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&[0x00, 0xFF, 0x00]);
        let scan = scan(&tag(3, 0x80, &frame));
        assert_eq!(bodies(&scan), ["\u{00FF}"]);
        assert_eq!(scan.incomplete, None);
    }

    /// タグ全体非同期化のエンコード（0xFF の後ろに、0x00 または 0xE0 以上・タグ末尾が続く場合に 0x00 を挿す）。
    fn encode_unsync(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for (index, &byte) in data.iter().enumerate() {
            out.push(byte);
            if byte == 0xFF {
                let next = data.get(index + 1).copied();
                if next.map_or(true, |n| n == 0x00 || n >= 0xE0) {
                    out.push(0x00);
                }
            }
        }
        out
    }

    #[test]
    fn v23_whole_tag_unsynchronisation_with_decoded_frame_sizes_reads_every_frame() {
        // 仕様の手順: タグデータ全体を先に戻してからフレームを歩く。フレームサイズは
        // 非同期化前（戻した後）の長さ。
        let mut raw = Vec::new();
        raw.extend_from_slice(&frame_v23(b"TIT2", 0, &[0x00, 0xFF]));
        raw.extend_from_slice(&frame_v23(b"TPE1", 0, &[0x00, 0xFF, 0xE0, b'A']));
        raw.extend_from_slice(&frame_v23(b"TALB", 0, &[0x00, b'o', b'k']));
        let scan = scan(&tag(3, 0x80, &encode_unsync(&raw)));
        assert_eq!(bodies(&scan), ["\u{00FF}", "\u{00FF}\u{00E0}A", "ok"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v23_stored_length_frame_sizes_are_resynchronised() {
        // 非準拠タガー: フレームサイズが非同期化後（格納長）で書かれている。
        // 2 フレーム目以降は 0xFF 0x00 の挿入で宣言サイズが実際の長さより長い。
        let mut raw = Vec::new();
        let first = encode_unsync(&[0x00, 0xFF]);
        let second = encode_unsync(&[0x00, 0xFF, 0xE0, b'A']);
        let third = encode_unsync(&[0x00, b'o', b'k']);
        for (id, data) in [
            (b"TIT2", &first),
            (b"TPE1", &second),
            (b"TALB", &third),
        ] {
            raw.extend_from_slice(id);
            raw.extend_from_slice(&(data.len() as u32).to_be_bytes());
            raw.extend_from_slice(&[0, 0]);
            raw.extend_from_slice(data);
        }
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(bodies(&scan), ["\u{00FF}", "\u{00FF}\u{00E0}A", "ok"]);
        assert_eq!(keywords(&scan), [Some("TIT2"), Some("TPE1"), Some("TALB")]);
        // 格納長での読み直し（復旧経路）なので未完を立てる。
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_stored_length_single_frame_without_padding_is_resynchronised() {
        let data = encode_unsync(&[0x00, 0xFF, 0xE0, b'B']);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(data.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&data);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(bodies(&scan), ["\u{00FF}\u{00E0}B"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_stored_length_frames_with_trailing_padding_are_resynchronised() {
        // 1 フレーム目が 0xFF 0x00 の挿入を含み、後ろにパディングが続くケース。
        // 2 フレーム目のヘッダ位置がずれるため、格納長での読み直しで揃う。
        let first = encode_unsync(&[0x00, 0xFF]);
        let second = encode_unsync(&[0x00, b'o', b'k']);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(first.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&first);
        raw.extend_from_slice(b"TALB");
        raw.extend_from_slice(&(second.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&second);
        raw.extend_from_slice(&[0u8; 8]);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(bodies(&scan), ["\u{00FF}", "ok"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v24_plain_size_retry_is_adopted_on_matching_frame_counts() {
        // 2.4、通常バイナリサイズで書かれた単一 TIT2（plain size 256 = 00 00 01 00）。
        // synchsafe 読みの第一歩行は 128 バイトで切り、複数値の前半 2 レコードだけ
        // 取れて次のヘッダ位置で失敗する。plain 読み直しは同じ 1 フレームで 4 レコード
        // 回収するため、フレーム数が同数でもレコード数で勝る読み直しを採用する。
        let mut text_values = "x".repeat(60);
        text_values.push('\0');
        text_values.push_str(&"y".repeat(65));
        text_values.push('\0');
        text_values.push('/');
        text_values.push_str(&"p".repeat(61));
        text_values.push('\0');
        text_values.push_str(&"q".repeat(65));
        assert_eq!(text_values.len(), 255);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(text_values.as_bytes());
        assert_eq!(payload.len(), 256);

        let mut frames = b"TIT2".to_vec();
        frames.extend_from_slice(&256u32.to_be_bytes());
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&payload);
        let scan = scan(&tag(4, 0, &frames));
        assert_eq!(
            bodies(&scan),
            ["x".repeat(60), "y".repeat(65), format!("/{}", "p".repeat(61)), "q".repeat(65)]
        );
        assert_eq!(
            keywords(&scan),
            [Some("TIT2"), Some("TIT2"), Some("TIT2"), Some("TIT2")]
        );
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_stored_length_frame_landing_on_the_next_header_is_not_dropped() {
        // 格納長タグで 1 フレーム目の挿入数 k=4。タグ全体を戻した列では宣言サイズが
        // 実際の長さより 4 バイト長く、cursor が 2 フレーム目のヘッダのサイズ欄（0 バイト）
        // に着地する。第一歩行はパディング終端と誤認して Ok になるが、格納バイト列での
        // 読み直しは 2 フレーム取れるので採用し、未完を立てる。
        let mut decoded = vec![0x00u8];
        for _ in 0..4 {
            decoded.extend_from_slice(&[0xFF, 0x00]);
        }
        let stored = encode_unsync(&decoded);
        assert_eq!(stored.len(), decoded.len() + 4);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(stored.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        raw.extend_from_slice(&frame_v23(b"TPE1", 0, &[0x00, b'a']));
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2"), Some("TPE1")]);
        assert_eq!(scan.records[1].body, "a");
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_stored_length_frame_swallowing_the_next_frame_is_not_rescued() {
        // 格納長タグで 1 フレーム目の挿入数 k=12（2 フレーム目のヘッダ 10 バイト＋
        // データ 2 バイト）。タグ全体を戻した列では cursor が 3 フレーム目のヘッダへ
        // 着地し、第一歩行は 2 フレーム目を飲み込んで末尾までちょうど Ok になる。
        // 証拠（失敗・誤着地）がないため再同期せず、第一歩行の結果をそのまま返す。
        let mut decoded = vec![0x00u8];
        for _ in 0..12 {
            decoded.extend_from_slice(&[0xFF, 0x00]);
        }
        let stored = encode_unsync(&decoded);
        assert_eq!(stored.len(), decoded.len() + 12);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(stored.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        raw.extend_from_slice(&frame_v23(b"TPE1", 0, &[0x00, b'b']));
        raw.extend_from_slice(&frame_v23(b"TALB", 0, &[0x00, b'c']));
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2"), Some("TALB")]);
        assert_eq!(scan.records[1].body, "c");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v23_compliant_tag_with_a_frame_like_tail_padding_and_trailing_garbage_is_kept() {
        // 準拠タグ（本文末尾が TPE1 フレーム様）＋全 0 パディング＋非 0 ゴミ 2 バイト。
        // 第一歩行は誤着地の証拠（パディング後の非 0）でゲートを通るが、格納側の歩行も
        // パディングで止まった後に非 0 が残る（格納側の誤着地）ため採用しない。
        // 第一歩行の本文を無傷で残し、未完（構造の未解決）を立てる。
        let mut decoded = vec![0x00u8];
        for _ in 0..12 {
            decoded.extend_from_slice(&[0xFF, 0x00]);
        }
        decoded.extend_from_slice(b"TPE1");
        decoded.extend_from_slice(&2u32.to_be_bytes());
        decoded.extend_from_slice(&[0, 0]);
        decoded.extend_from_slice(&[0x00, b'a']);
        let stored = encode_unsync(&decoded);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(decoded.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        raw.extend_from_slice(&[0u8; 8]);
        raw.extend_from_slice(&[0x01, 0x02]);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2")]);
        let mut expected = String::new();
        for _ in 0..12 {
            expected.push('\u{00FF}');
            expected.push('\0');
        }
        expected.push_str("TPE1\0\0\0\u{0002}\0\0\0a");
        assert_eq!(bodies(&scan), [expected]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_mislanded_walk_without_stored_recovery_is_incomplete() {
        // 第一歩行がパディング（0 バイト）で止まり、その後に非 0 バイトが残る
        // （誤着地の証拠）が、格納バイト列の歩行は失敗して回収できない場合。
        // 第一歩行の結果を残しつつ未完（構造の未解決）を立てる。
        let decoded = [0x00u8, 0xFF, 0x00, 0xFF, 0x00];
        let stored = encode_unsync(&decoded);
        assert_eq!(stored.len(), 7);
        let garbage = [0x01u8, 0x02, 0x00, 0x03];
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(stored.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        raw.extend_from_slice(&garbage);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2")]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_compliant_tag_with_a_frame_like_binary_tail_is_kept() {
        // 仕様準拠の 2.3 タグ（宣言サイズ＝復号長 37）。本文末尾 12 バイトが有効な
        // TPE1 フレームに見える並びでも、第一歩行は末尾までちょうど Ok なので証拠が
        // なく、再同期で置き換えない。
        let mut decoded = vec![0x00u8];
        for _ in 0..12 {
            decoded.extend_from_slice(&[0xFF, 0x00]);
        }
        decoded.extend_from_slice(b"TPE1");
        decoded.extend_from_slice(&2u32.to_be_bytes());
        decoded.extend_from_slice(&[0, 0]);
        decoded.extend_from_slice(&[0x00, b'a']);
        assert_eq!(decoded.len(), 37);
        let stored = encode_unsync(&decoded);
        assert_eq!(stored.len(), 49);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(decoded.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2")]);
        let mut expected = String::new();
        for _ in 0..12 {
            expected.push('\u{00FF}');
            expected.push('\0');
        }
        expected.push_str("TPE1\0\0\0\u{0002}\0\0\0a");
        assert_eq!(bodies(&scan), [expected]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v23_compliant_tag_with_a_frame_like_binary_tail_and_padding_is_kept() {
        // 同じ準拠タグに全 0 のパディングを付けた場合。第一歩行はパディングで止まるが
        // 残りは全 0 なので誤着地の証拠はなく、再同期で置き換えない。
        let mut decoded = vec![0x00u8];
        for _ in 0..12 {
            decoded.extend_from_slice(&[0xFF, 0x00]);
        }
        decoded.extend_from_slice(b"TPE1");
        decoded.extend_from_slice(&2u32.to_be_bytes());
        decoded.extend_from_slice(&[0, 0]);
        decoded.extend_from_slice(&[0x00, b'a']);
        let stored = encode_unsync(&decoded);
        let mut raw = Vec::new();
        raw.extend_from_slice(b"TIT2");
        raw.extend_from_slice(&(decoded.len() as u32).to_be_bytes());
        raw.extend_from_slice(&[0, 0]);
        raw.extend_from_slice(&stored);
        raw.extend_from_slice(&[0u8; 8]);
        let scan = scan(&tag(3, 0x80, &raw));
        assert_eq!(keywords(&scan), [Some("TIT2")]);
        let mut expected = String::new();
        for _ in 0..12 {
            expected.push('\u{00FF}');
            expected.push('\0');
        }
        expected.push_str("TPE1\0\0\0\u{0002}\0\0\0a");
        assert_eq!(bodies(&scan), [expected]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn v22_stored_length_frames_are_resynchronised() {
        // 2.2 もタグ全体非同期化＋格納長サイズの同じ再同期を受ける。
        let data = encode_unsync(&[0x00, 0xFF]);
        let mut raw = b"TT2".to_vec();
        raw.extend_from_slice(&[
            ((data.len() >> 16) & 0xFF) as u8,
            ((data.len() >> 8) & 0xFF) as u8,
            (data.len() & 0xFF) as u8,
        ]);
        raw.extend_from_slice(&data);
        let scan = scan(&tag(2, 0x80, &raw));
        assert_eq!(bodies(&scan), ["\u{00FF}"]);
        assert_eq!(keywords(&scan), [Some("TT2")]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v23_without_the_unsynchronisation_flag_keeps_the_bytes_as_stored() {
        // 非同期化フラグが無いタグでは 0xFF 0x00 を戻さない（本文のバイト列を変えない）。
        let payload = [0x00u8, 0xFF, 0x00, 0xE0];
        let frame = frame_v23(b"TIT2", 0, &payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&scan), ["\u{00FF}\u{0000}\u{00E0}"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn wxxx_has_a_descriptor_but_other_w_frames_do_not() {
        let mut wxxx = vec![3u8];
        wxxx.extend_from_slice(b"homepage");
        wxxx.push(0);
        wxxx.extend_from_slice(b"https://example.invalid/");
        let frames = [
            frame_v23(b"WXXX", 0, &wxxx),
            frame_v23(b"WOAR", 0, b"https://artist.invalid/"),
        ]
        .concat();
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(
            bodies(&scan),
            ["https://example.invalid/", "https://artist.invalid/"]
        );
        assert_eq!(scan.records[0].keyword.as_deref(), Some("homepage"));
        assert_eq!(scan.records[1].label, "ID3v2 URL");
    }

    #[test]
    fn priv_reports_the_owner() {
        let mut payload = b"com.example.app".to_vec();
        payload.push(0);
        payload.extend_from_slice(&[1, 2, 3]);
        let scan = scan(&tag(3, 0, &frame_v23(b"PRIV", 0, &payload)));
        assert_eq!(bodies(&scan), [""]);
        assert_eq!(
            scan.records[0].detail.as_deref(),
            Some("owner=com.example.app;bytes=19")
        );
    }

    #[test]
    fn tail_footer_tag_is_read_as_a_second_tag() {
        // 先頭タグ（TIT2）＋音声風バイト列＋末尾タグ（TXXX prompt）。
        let mut txxx = vec![3u8];
        txxx.extend_from_slice(b"prompt");
        txxx.push(0);
        txxx.extend_from_slice(b"tail prompt");
        let tail = {
            let mut frames = frame_v24(b"TXXX", 0, &txxx);
            let mut tag = b"ID3\x04\x00\x10".to_vec();
            // サイズはフッタを含む（フレーム＋フッタ10バイト）。
            let size = frames.len() + 10;
            tag.extend_from_slice(&synchsafe(size));
            tag.append(&mut frames);
            let mut footer = b"3DI\x04\x00\x10".to_vec();
            footer.extend_from_slice(&synchsafe(size));
            tag.extend_from_slice(&footer);
            tag
        };
        let mut file = tag(4, 0, &frame_v24(b"TIT2", 0, &text(3, b"head title")));
        file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 0x00]);
        file.extend_from_slice(&tail);

        let scan = scan_mp3(&file);
        assert_eq!(bodies(&scan), ["head title", "tail prompt"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn a_single_footer_tag_is_not_read_twice() {
        // 2.4 タグ 1 個だけ（フッタ付き）。先頭タグと末尾タグは同一なので二重に読まない。
        let mut frames = frame_v24(b"TIT2", 0, &text(3, b"only tag"));
        let mut tag_bytes = b"ID3\x04\x00\x10".to_vec();
        let size = frames.len() + 10;
        tag_bytes.extend_from_slice(&synchsafe(size));
        tag_bytes.append(&mut frames);
        let mut footer = b"3DI\x04\x00\x10".to_vec();
        footer.extend_from_slice(&synchsafe(size));
        tag_bytes.extend_from_slice(&footer);

        let scan = scan_mp3(&tag_bytes);
        assert_eq!(bodies(&scan), ["only tag"]);
    }

    #[test]
    fn mp3_detection_requires_a_valid_frame_header() {
        // MPEG-1 Layer III、128 kbps、44.1 kHz。
        assert!(looks_like_mpeg_audio(&[0xFF, 0xFB, 0x90, 0x00]));
        // layer 00 は予約。
        assert!(!looks_like_mpeg_audio(&[0xFF, 0xF9, 0x90, 0x00]));
        // bitrate index 0000 は不正。
        assert!(!looks_like_mpeg_audio(&[0xFF, 0xFB, 0x00, 0x00]));
        // フレーム同期が無い。
        assert!(!looks_like_mpeg_audio(&[0x49, 0x44, 0x33, 0x04]));
        assert!(!looks_like_mpeg_audio(&[0xFF]));
    }

    #[test]
    fn scan_mp3_without_a_tag_returns_no_records() {
        let file = [0xFF, 0xFB, 0x90, 0x00, 0x00, 0x01, 0x02];
        let scan = scan_mp3(&file);
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn scan_mp3_with_a_broken_tag_size_is_incomplete() {
        let mut file = b"ID3\x03\x00\x00\x80\x00\x00\x00".to_vec();
        file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        let scan = scan_mp3(&file);
        assert!(scan.records.is_empty());
        assert!(scan.incomplete.is_some());
    }

    #[test]
    fn v24_frame_unsynchronisation_is_reversed_before_skipping_extra_fields() {
        // タグ全体非同期化＋grouping。グループ ID が 0xFF で、格納時は 0xFF 0x00 に
        // なっている。戻してから追加フィールドを読み飛ばす必要がある。
        let mut frame = b"TIT2".to_vec();
        frame.extend_from_slice(&synchsafe(5));
        frame.extend_from_slice(&[0, 0x40]); // grouping
        frame.extend_from_slice(&[0xFF, 0x00, 0x00, b'h', b'i']);
        let scan = scan(&tag(4, 0x80, &frame));
        assert_eq!(bodies(&scan), ["hi"]);
    }

    #[test]
    fn a_trailing_odd_byte_of_utf16_text_is_kept_as_a_replacement() {
        // エンコーディング 1（UTF-16 BOM）で本文が奇数の壊れたフレーム。
        let payload = vec![0x01u8, 0xFE, 0xFF, 0x00, b'a', 0x7F];
        let scan = scan(&tag(3, 0, &frame_v23(b"TIT2", 0, &payload)));
        assert_eq!(bodies(&scan), ["a\u{FFFD}"]);
    }

    #[test]
    fn tenc_uses_a_registered_label() {
        let scan = scan(&tag(3, 0, &frame_v23(b"TENC", 0, &text(3, b"a person"))));
        assert_eq!(bodies(&scan), ["a person"]);
        assert_eq!(scan.records[0].label, "Encoded By");
    }

    #[test]
    fn tag_over_the_block_limit_is_skipped_as_incomplete() {
        // タグヘッダの宣言サイズが 64 MB を超える。中身は読まずにスキップする。
        let mut file = b"ID3\x03\x00\x00".to_vec();
        file.extend_from_slice(&synchsafe(MAX_TAG_BYTES + 1));
        let scan = scan(&file);
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn split_values_stops_at_the_given_limit() {
        assert_eq!(
            split_values("a\0b\0c\0d", 3),
            (vec!["a".to_owned(), "b".to_owned(), "c".to_owned()], true)
        );
        assert_eq!(
            split_values("a\0b", 1),
            (vec!["a".to_owned()], true)
        );
        assert_eq!(
            split_values("", 3),
            (vec![String::new()], false)
        );
        assert_eq!(split_values("a", 1), (vec!["a".to_owned()], false));
        assert_eq!(split_values("a", 0), (Vec::new(), true));
    }

    #[test]
    fn compressed_frame_at_the_declared_and_actual_limit_completes() {
        // 宣言解凍後サイズ = 上限ちょうど、実解凍量は小さい → 読める。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&text(3, b"ok")).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (MAX_VALUE_BYTES as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TIT2", 0x80, &payload);
        let small = scan(&tag(3, 0, &frame));
        assert_eq!(bodies(&small), ["ok"]);
        assert_eq!(
            small.records[0].detail.as_deref(),
            Some("uncompressed-bytes=67108864")
        );
        assert_eq!(small.incomplete, None);

        // 宣言解凍後サイズ = 上限ちょうど、実解凍量も上限ちょうど → 読める。
        let decompressed = vec![0u8; MAX_VALUE_BYTES];
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&decompressed).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (MAX_VALUE_BYTES as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"PRIV", 0x80, &payload);
        let full = scan(&tag(3, 0, &frame));
        assert_eq!(full.records.len(), 1);
        assert_eq!(full.records[0].label, "ID3v2 PRIV");
        assert!(full.records[0].body.is_empty());
        assert_eq!(
            full.records[0].detail.as_deref(),
            Some("uncompressed-bytes=67108864;owner=;bytes=67108864")
        );
        assert_eq!(full.incomplete, None);
    }

    #[test]
    fn compressed_multi_value_frame_at_the_value_limit_is_capped() {
        // 宣言＝実解凍量＝64 MiB の TXXX に大量の複数値。全件を生成せず 4096 件で
        // 打ち切り、保持 4096 件＋limit-reached を返す。
        let mut decoded = Vec::with_capacity(MAX_VALUE_BYTES);
        decoded.push(0x00);
        decoded.push(b'd');
        decoded.push(0x00);
        while decoded.len() < MAX_VALUE_BYTES {
            decoded.push(b'v');
            if decoded.len() < MAX_VALUE_BYTES {
                decoded.push(0x00);
            }
        }
        assert_eq!(decoded.len(), MAX_VALUE_BYTES);
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&decoded).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (MAX_VALUE_BYTES as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TXXX", 0x80, &payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn txxx_long_description_multi_value_is_bounded() {
        // description 1 MiB＋複数値 100 件。label と keyword の複製総量が上限
        // （64 MiB）に達した時点で打ち切り、件数と値は正常に保つ。
        let description = "d".repeat(1 << 20);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0x00);
        for index in 0..100 {
            if index > 0 {
                payload.push(0x00);
            }
            payload.push(b'v');
        }
        let frame = frame_v23(b"TXXX", 0, &payload);
        let scan = scan(&tag(3, 0, &frame));
        // 1 レコードあたり label 1 MiB＋keyword 1 MiB、上限 64 MiB → 32 件。
        assert_eq!(scan.records.len(), 32);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        for record in &scan.records {
            assert_eq!(record.body, "v");
            assert_eq!(record.label.as_ref(), description);
            assert_eq!(record.keyword.as_deref(), Some(description.as_str()));
        }
    }

    #[test]
    fn budget_rejection_after_partial_emission_continues_walking() {
        let description = "d".repeat(2 * 1024 * 1024);
        let build = |values: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(description.as_bytes());
            payload.push(0x00);
            for index in 0..values {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };
        let mut frames = build(14);
        for _ in 0..4080 {
            frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"a")));
        }
        // 残り枠 2 に対し値 3 件。1 件だけ発行後に予算棄却される。
        frames.extend_from_slice(&build(3));
        frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"after")));
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.records.last().unwrap().body, "after");
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn budget_rejection_does_not_stop_the_tag_walk() {
        let description = "d".repeat(2 * 1024 * 1024);
        let build = |values: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(description.as_bytes());
            payload.push(0x00);
            for index in 0..values {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };
        let mut frames = build(15);
        for _ in 0..4080 {
            frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"a")));
        }
        frames.extend_from_slice(&build(2));
        frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"after")));
        let scan = scan(&tag(3, 0, &frames));
        // 4095 件保持後の 2 値フレームは予算棄却され、残り枠 1 は後続の安い TIT2 が使う。
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.records.last().unwrap().body, "after");
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn overflow_frame_does_not_charge_budget_for_discarded_records() {
        let description = "d".repeat(2 * 1024 * 1024);
        let build = |values: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(description.as_bytes());
            payload.push(0x00);
            for index in 0..values {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };
        let mut first_frames = Vec::new();
        for _ in 0..4095 {
            first_frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"a")));
        }
        // 残り枠 1 に対し値 2 件。2 件目は破棄され、予算を消費しない。
        first_frames.extend_from_slice(&build(2));
        let first = tag(3, 0, &first_frames);
        let second = tag(3, 0, &build(15));

        let mut budget = CloneBudget::new();
        let first_scan = scan_with_budget(&first, &mut budget);
        assert_eq!(first_scan.records.len(), 4096);
        assert_eq!(
            first_scan.incomplete,
            Some(ScanIncompleteReason::LimitReached)
        );
        let second_scan = scan_with_budget(&second, &mut budget);
        // 破棄分（4 MiB）を課金しないため 14 件取れる（課金すると 13 件になる）。
        assert_eq!(second_scan.records.len(), 14);
        assert_eq!(
            second_scan.incomplete,
            Some(ScanIncompleteReason::LimitReached)
        );
    }

    #[test]
    fn txxx_key_clone_budget_is_block_wide_across_compressed_frames() {
        // description 8 MiB（label+keyword で 16 MiB/レコード）＋値 2 件の圧縮 TXXX を 4 個。
        // 予算 64 MiB はファイル内タグ全体で数え、detail トークンも算入するため 3 件で打ち切る。
        let description = "d".repeat(8 * 1024 * 1024);
        let mut decompressed = vec![0x00u8];
        decompressed.extend_from_slice(description.as_bytes());
        decompressed.push(0x00);
        decompressed.extend_from_slice(b"v0\0v1");
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&decompressed).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (decompressed.len() as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TXXX", 0x80, &payload);
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.extend_from_slice(&frame);
        }
        let scan = scan(&tag(3, 0, &frames));
        // detail トークン（uncompressed-bytes 等）も複製コストに算入されるため 3 件。
        assert_eq!(scan.records.len(), 3);
        assert_eq!(bodies(&scan), ["v0", "v1", "v0"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn txxx_key_clone_budget_exact_zero_cost_and_first_record_exception() {
        let build = |description: &str, values: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(description.as_bytes());
            payload.push(0x00);
            for index in 0..values {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };

        // 2 MiB の description（1 レコード 4 MiB）で 16 件 = 64 MiB ちょうど → 完了。
        let description = "d".repeat(2 * 1024 * 1024);
        let exact = scan(&tag(3, 0, &build(&description, 16)));
        assert_eq!(exact.records.len(), 16);
        assert_eq!(exact.incomplete, None);

        // description が空なら複製コスト 0。件数上限ちょうど（4096 件）まで完了する。
        let empty_desc = scan(&tag(3, 0, &build("", 4096)));
        assert_eq!(empty_desc.records.len(), 4096);
        assert_eq!(empty_desc.incomplete, None);
        assert!(empty_desc
            .records
            .iter()
            .all(|record| record.keyword.as_deref() == Some("")));

        // 33 MiB の description（1 レコード 66 MiB > 64 MiB）。1 件目だけ例外で保持し、
        // 2 件目で打ち切る。
        let huge = "d".repeat(33 * 1024 * 1024);
        let first_only = scan(&tag(3, 0, &build(&huge, 2)));
        assert_eq!(first_only.records.len(), 1);
        assert_eq!(bodies(&first_only), ["v"]);
        assert_eq!(first_only.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn invalid_dli_priority_over_block_count_limit() {
        let mut frames = Vec::new();
        for _ in 0..4096 {
            frames.extend_from_slice(&frame_v24(b"TIT2", 0, &text(3, b"a")));
        }
        frames.extend_from_slice(&frame_v24(
            b"TPE1",
            0x01,
            &[0x80, 0, 0, 0, 0x00, b'x'],
        ));
        let scan = scan(&tag(4, 0, &frames));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn v24_encrypted_grouping_and_dli_fields_are_validated() {
        // grouping(0x40)＋暗号化(0x04)＋DLI(0x01)。DLI は 2 バイトの後。
        let mut valid = vec![0x07u8, 0x00];
        valid.extend_from_slice(&synchsafe(16));
        let frame = frame_v24(b"TIT2", 0x45, &valid);
        let valid_scan = scan(&tag(4, 0, &frame));
        assert_eq!(valid_scan.records.len(), 1);
        assert!(valid_scan.records[0].body.is_empty());
        assert_eq!(
            valid_scan.records[0].detail.as_deref(),
            Some("bytes=6")
        );
        assert_eq!(valid_scan.incomplete, None);

        let invalid = [0x07u8, 0x00, 0x80, 0, 0, 0];
        let frame = frame_v24(b"TIT2", 0x45, &invalid);
        let invalid_scan = scan(&tag(4, 0, &frame));
        assert_eq!(invalid_scan.records.len(), 1);
        assert_eq!(
            invalid_scan.records[0].detail.as_deref(),
            Some("bytes=6")
        );
        assert_eq!(
            invalid_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn partial_remaining_block_with_multi_values_completes_or_limits() {
        let mut frames = Vec::new();
        for _ in 0..4090 {
            frames.extend_from_slice(&frame_v23(b"TIT2", 0, &text(3, b"a")));
        }
        let build_multi = |count: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(b"prompt");
            payload.push(0x00);
            for index in 0..count {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };
        let exact_frames = frames.clone();
        let mut exact = exact_frames.clone();
        exact.extend_from_slice(&build_multi(6));
        let exact_scan = scan(&tag(3, 0, &exact));
        assert_eq!(exact_scan.records.len(), 4096);
        assert_eq!(exact_scan.incomplete, None);

        let mut over = exact_frames;
        over.extend_from_slice(&build_multi(7));
        let over_scan = scan(&tag(3, 0, &over));
        assert_eq!(over_scan.records.len(), 4096);
        assert_eq!(over_scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn v24_encrypted_frame_with_invalid_dli_is_incomplete() {
        // 暗号化（0x04）＋DLI（0x01）。DLI の 4 バイトは暗号化方式 1 バイトの後。
        let payload = [0x00u8, 0x80, 0, 0, 0];
        let frame = frame_v24(b"TIT2", 0x05, &payload);
        let invalid_scan = scan(&tag(4, 0, &frame));
        assert_eq!(invalid_scan.records.len(), 1);
        assert!(invalid_scan.records[0].body.is_empty());
        assert_eq!(
            invalid_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        // DLI が正しければ完了（本文は暗号化のため空のまま）。
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(&synchsafe(16));
        let frame = frame_v24(b"TIT2", 0x05, &payload);
        let ok_scan = scan(&tag(4, 0, &frame));
        assert_eq!(ok_scan.records.len(), 1);
        assert_eq!(ok_scan.incomplete, None);
    }

    #[test]
    fn invalid_dli_priority_is_structure_unresolved_over_limit() {
        // DLI 不正（構造未解決）＋実解凍量上限超過。構造未解決を優先する。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            encoder.write_all(&chunk).unwrap();
        }
        let compressed = encoder.finish().unwrap();
        let mut payload = vec![0x80u8, 0, 0, 0];
        payload.extend_from_slice(&compressed);
        let frame = frame_v24(b"TIT2", 0x09, &payload);
        let scan = scan(&tag(4, 0, &frame));
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].body.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn compressed_frame_failures_keep_walking_and_report_reasons() {
        // 上限超過フレームを挟んでも前後のフレームは読み、未完（LimitReached）を残す。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"tiny").unwrap();
        let tiny = encoder.finish().unwrap();
        let mut oversized = ((MAX_VALUE_BYTES + 1) as u32).to_be_bytes().to_vec();
        oversized.extend_from_slice(&tiny);
        let frames = [
            frame_v23(b"TIT2", 0, &text(3, b"before")),
            frame_v23(b"TPE1", 0x80, &oversized),
            frame_v23(b"TALB", 0, &text(3, b"after")),
        ]
        .concat();
        let limit_scan = scan(&tag(3, 0, &frames));
        assert_eq!(bodies(&limit_scan), ["before", "", "after"]);
        assert_eq!(
            keywords(&limit_scan),
            [Some("TIT2"), Some("TPE1"), Some("TALB")]
        );
        assert_eq!(limit_scan.incomplete, Some(ScanIncompleteReason::LimitReached));

        // zlib 破損フレームを挟んだ場合は構造未解決。
        let mut broken = 64u32.to_be_bytes().to_vec();
        broken.extend_from_slice(b"not zlib at all");
        let frames = [
            frame_v23(b"TIT2", 0, &text(3, b"before")),
            frame_v23(b"TPE1", 0x80, &broken),
            frame_v23(b"TALB", 0, &text(3, b"after")),
        ]
        .concat();
        let broken_scan = scan(&tag(3, 0, &frames));
        assert_eq!(bodies(&broken_scan), ["before", "", "after"]);
        assert_eq!(
            broken_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v24_compressed_frame_failures_without_dli_report_reasons() {
        // 2.4 の圧縮フラグ（DLI なし）でも実解凍量超過は LimitReached。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            encoder.write_all(&chunk).unwrap();
        }
        let compressed = encoder.finish().unwrap();
        let frame = frame_v24(b"TIT2", 0x08, &compressed);
        let overflow_scan = scan(&tag(4, 0, &frame));
        assert_eq!(overflow_scan.records.len(), 1);
        assert!(overflow_scan.records[0].body.is_empty());
        assert_eq!(overflow_scan.incomplete, Some(ScanIncompleteReason::LimitReached));

        // zlib 破損は StructureUnresolved。
        let frame = frame_v24(b"TIT2", 0x08, b"not zlib at all");
        let broken_scan = scan(&tag(4, 0, &frame));
        assert_eq!(broken_scan.records.len(), 1);
        assert!(broken_scan.records[0].body.is_empty());
        assert_eq!(
            broken_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn v24_invalid_or_truncated_dli_is_incomplete() {
        // DLI の synchsafe に高位ビットが立っている。
        let payload = [0x80u8, 0, 0, 0, 0x00, b'o', b'k'];
        let frame = frame_v24(b"TIT2", 0x01, &payload);
        let invalid_scan = scan(&tag(4, 0, &frame));
        assert_eq!(bodies(&invalid_scan), ["ok"]);
        assert_eq!(
            invalid_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        // DLI の 4 バイトが揃っていない。
        let frame = frame_v24(b"TIT2", 0x01, &[0x00, 0x00]);
        let truncated_scan = scan(&tag(4, 0, &frame));
        assert_eq!(truncated_scan.records.len(), 1);
        assert_eq!(
            truncated_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn compressed_comm_and_priv_detail_tokens_count_toward_budget() {
        // COMM の desc= トークン（8 MiB）を複製する圧縮フレームを 10 個並べる。
        let description = "d".repeat(8 * 1024 * 1024);
        let mut decompressed = vec![0u8, b'e', b'n', b'g'];
        decompressed.extend_from_slice(description.as_bytes());
        decompressed.push(0x00);
        decompressed.extend_from_slice(b"body");
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&decompressed).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (decompressed.len() as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let comm = frame_v23(b"COMM", 0x80, &payload);
        let mut frames = Vec::new();
        for _ in 0..10 {
            frames.extend_from_slice(&comm);
        }
        let comm_scan = scan(&tag(3, 0, &frames));
        assert_eq!(comm_scan.records.len(), 7);
        assert_eq!(comm_scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert!(comm_scan
            .records
            .iter()
            .all(|record| record.body == "body"
                && record.keyword.as_deref() == Some("COMM")
                && record.detail.as_deref().is_some_and(|detail| detail.contains("desc="))));

        // PRIV の owner= トークン（8 MiB）を複製する圧縮フレームを 10 個並べる。
        let owner = "o".repeat(8 * 1024 * 1024);
        let mut decompressed = owner.as_bytes().to_vec();
        decompressed.push(0x00);
        decompressed.push(b'x');
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&decompressed).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = (decompressed.len() as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let priv_frame = frame_v23(b"PRIV", 0x80, &payload);
        let mut frames = Vec::new();
        for _ in 0..10 {
            frames.extend_from_slice(&priv_frame);
        }
        let priv_scan = scan(&tag(3, 0, &frames));
        assert_eq!(priv_scan.records.len(), 7);
        assert_eq!(priv_scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        assert!(priv_scan.records.iter().all(|record| record.body.is_empty()
            && record.keyword.as_deref() == Some("PRIV")
            && record.detail.as_deref().is_some_and(|detail| detail.contains("owner="))));
    }

    #[test]
    fn mp3_leading_and_tail_tags_share_the_clone_budget() {
        let description = "d".repeat(4 * 1024 * 1024);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0x00);
        for index in 0..8 {
            if index > 0 {
                payload.push(0x00);
            }
            payload.push(b'v');
        }
        let leading = tag(3, 0, &frame_v23(b"TXXX", 0, &payload));
        let tail = tag(3, 0, &frame_v23(b"TXXX", 0, &[0x00, b'p', 0x00, b't']));
        let mut footer = b"3DI\x04\x00".to_vec();
        footer.push(0x00);
        footer.extend_from_slice(&synchsafe(tail.len()));
        let mut file = leading.clone();
        file.extend_from_slice(&tail);
        file.extend_from_slice(&footer);
        let scan = scan_mp3(&file);
        // 先頭タグ 8 値で予算 64 MiB をちょうど使い切るため、末尾タグのレコードは拒否される。
        assert_eq!(scan.records.len(), 8);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn budget_rejection_continues_walking_and_keeps_zero_cost_records() {
        let description = "d".repeat(2 * 1024 * 1024);
        let build = |desc: &str, values: usize| {
            let mut payload = vec![0x00u8];
            payload.extend_from_slice(desc.as_bytes());
            payload.push(0x00);
            for index in 0..values {
                if index > 0 {
                    payload.push(0x00);
                }
                payload.push(b'v');
            }
            frame_v23(b"TXXX", 0, &payload)
        };
        let frames = [
            build(&description, 16),
            build(&description, 2),
            build("", 1),
        ]
        .concat();
        let scan = scan(&tag(3, 0, &frames));
        // 予算超過後も走査を続け、コスト 0 のレコードは保持する。
        assert_eq!(scan.records.len(), 17);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
        let last = scan.records.last().unwrap();
        assert_eq!(last.body, "v");
        assert_eq!(last.keyword.as_deref(), Some(""));
    }

    #[test]
    fn presence_and_zero_cost_records_consume_the_first_record_exception() {
        // 存在レコード（暗号化）が先にあると、後続の巨大レコードは例外を使えない。
        let huge = "d".repeat(33 * 1024 * 1024);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(huge.as_bytes());
        payload.push(0x00);
        payload.extend_from_slice(b"v\0v");
        let frames = [
            frame_v23(b"TIT2", 0x40, b"cipher"),
            frame_v23(b"TXXX", 0, &payload),
        ]
        .concat();
        let presence_scan = scan(&tag(3, 0, &frames));
        assert_eq!(presence_scan.records.len(), 1);
        assert_eq!(presence_scan.records[0].keyword.as_deref(), Some("TIT2"));
        assert_eq!(presence_scan.incomplete, Some(ScanIncompleteReason::LimitReached));

        // コスト 0 のレコードも例外を消費する。
        let frames = [
            frame_v23(b"TXXX", 0, &[0x00, 0x00, b'v']),
            frame_v23(b"TXXX", 0, &payload),
        ]
        .concat();
        let zero_scan = scan(&tag(3, 0, &frames));
        assert_eq!(zero_scan.records.len(), 1);
        assert_eq!(zero_scan.records[0].body, "v");
        assert_eq!(zero_scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn incomplete_reason_merges_across_frames_and_tag_truncation() {
        // フレーム間: 上限超過 → DLI 不正で構造未解決を優先。
        let mut limit_payload = ((MAX_VALUE_BYTES + 1) as u32).to_be_bytes().to_vec();
        limit_payload.extend_from_slice(b"x");
        let frames = [
            frame_v24(b"TIT2", 0x08, &limit_payload),
            frame_v24(b"TIT2", 0x01, &[0x80, 0, 0, 0]),
        ]
        .concat();
        let frame_scan = scan(&tag(4, 0, &frames));
        assert_eq!(
            frame_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );

        // タグ切り詰め（構造未解決）＋件数上限（LimitReached）→ 構造未解決。
        let mut body = Vec::new();
        let one = frame_v23(b"TIT2", 0, &text(3, b"a"));
        for _ in 0..4097 {
            body.extend_from_slice(&one);
        }
        let declared = body.len() + 100;
        let mut file = b"ID3\x03\x00\x00".to_vec();
        file.extend_from_slice(&synchsafe(declared));
        file.extend_from_slice(&body);
        let tag_scan = scan(&file);
        assert_eq!(tag_scan.records.len(), 4096);
        assert_eq!(
            tag_scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn tail_tags_merge_limit_and_structure_reasons() {
        let mut limit_payload = ((MAX_VALUE_BYTES + 1) as u32).to_be_bytes().to_vec();
        limit_payload.extend_from_slice(b"x");
        let leading = tag(3, 0, &frame_v23(b"TIT2", 0x80, &limit_payload));
        let tail = tag(4, 0, &frame_v24(b"TIT2", 0x01, &[0x80, 0, 0, 0]));
        let mut footer = b"3DI\x04\x00".to_vec();
        footer.push(0x00);
        footer.extend_from_slice(&synchsafe(tail.len()));
        let mut file = leading.clone();
        file.extend_from_slice(&tail);
        file.extend_from_slice(&footer);
        let scan = scan_mp3(&file);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn presence_frame_at_full_block_is_not_charged() {
        let mut frames = Vec::new();
        for _ in 0..4096 {
            frames.extend_from_slice(&frame_v23(b"TXXX", 0, &[0x00, 0x00, b'v']));
        }
        // 残り枠 0 の位置に暗号化フレーム（存在レコード経路）。
        frames.extend_from_slice(&frame_v23(b"TIT2", 0x40, b"cipher"));
        let first = tag(3, 0, &frames);
        let description = "d".repeat(2 * 1024 * 1024);
        let mut payload = vec![0x00u8];
        payload.extend_from_slice(description.as_bytes());
        payload.push(0x00);
        for index in 0..16 {
            if index > 0 {
                payload.push(0x00);
            }
            payload.push(b'v');
        }
        let second = tag(3, 0, &frame_v23(b"TXXX", 0, &payload));
        let mut budget = CloneBudget::new();
        let first_scan = scan_with_budget(&first, &mut budget);
        assert_eq!(first_scan.records.len(), 4096);
        assert_eq!(
            first_scan.incomplete,
            Some(ScanIncompleteReason::LimitReached)
        );
        let second_scan = scan_with_budget(&second, &mut budget);
        assert_eq!(second_scan.records.len(), 16);
        assert_eq!(second_scan.incomplete, None);
    }

    #[test]
    fn tail_tag_keeps_the_limit_reached_reason() {
        let mut file = b"junk".to_vec();
        file.extend_from_slice(b"ID3\x03\x00\x00");
        file.extend_from_slice(&synchsafe(MAX_TAG_BYTES));
        // 末尾フッタ（3DI）。サイズ 10 で開始位置 4 を指す。
        file.extend_from_slice(b"3DI\x04\x00\x00\x00\x00\x00\x0a");
        assert_eq!(file.len(), 24);
        let scan = scan_mp3(&file);
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn block_record_limit_exactly_with_padding_completes() {
        // 4096 件ちょうど＋パディング。上限到達だけで未完にしない。
        let one = frame_v23(b"TIT2", 0, &text(3, b"a"));
        let mut frames = Vec::with_capacity(one.len() * 4096 + 8);
        for _ in 0..4096 {
            frames.extend_from_slice(&one);
        }
        frames.extend_from_slice(&[0u8; 8]);
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn block_record_limit_exactly_without_padding_completes() {
        let one = frame_v23(b"TIT2", 0, &text(3, b"a"));
        let mut frames = Vec::with_capacity(one.len() * 4096);
        for _ in 0..4096 {
            frames.extend_from_slice(&one);
        }
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn multi_value_frame_records_are_capped_at_the_block_limit() {
        // 1 フレームが複数値で 5000 レコードを生む場合も、タグ件数上限 4096 件で
        // レコード単位に打ち切る。
        let mut payload = vec![0x00u8];
        for index in 0..5000 {
            if index > 0 {
                payload.push(0);
            }
            payload.push(b'v');
        }
        let frame = frame_v24(b"TIT2", 0, &payload);
        let scan = scan(&tag(4, 0, &frame));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn tag_of_exact_block_limit_is_read() {
        // ID3 タグ全体（10 バイトのヘッダを含む）がちょうど 64 MB。
        let payload_len = MAX_TAG_BYTES - 10;
        let mut payload = frame_v23(b"TIT2", 0, &text(3, b"ok"));
        payload.resize(payload_len, 0);
        let mut file = b"ID3\x03\x00\x00".to_vec();
        file.extend_from_slice(&synchsafe(payload_len));
        file.extend_from_slice(&payload);
        assert_eq!(file.len(), MAX_TAG_BYTES);
        let scan = scan(&file);
        assert_eq!(bodies(&scan), ["ok"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn tag_one_byte_over_the_block_limit_is_skipped() {
        // タグ全体で上限を 1 バイト超える（ヘッダを含めた判定）。
        let declared = MAX_TAG_BYTES - 10 + 1;
        let mut file = b"ID3\x03\x00\x00".to_vec();
        file.extend_from_slice(&synchsafe(declared));
        let scan = scan(&file);
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn frame_count_limit_is_reported_incomplete() {
        // ブロックあたりのフレーム件数上限 4096。4097 件目の手前で打ち切る。
        let one = frame_v23(b"TIT2", 0, &text(3, b"a"));
        let mut frames = Vec::with_capacity(one.len() * 4097);
        for _ in 0..4097 {
            frames.extend_from_slice(&one);
        }
        let scan = scan(&tag(3, 0, &frames));
        assert_eq!(scan.records.len(), 4096);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn compressed_frame_over_the_value_limit_is_not_inflated() {
        // 宣言解凍後サイズは上限ちょうど（64 MiB）だが、実解凍量が上限を超える。
        // 展開せず存在レコードを残し、上限打ち切り（LimitReached）を立てる。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            encoder.write_all(&chunk).unwrap();
        }
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < MAX_VALUE_BYTES);

        let mut payload = (MAX_VALUE_BYTES as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TIT2", 0x80, &payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].body.is_empty());
        let expected_bytes = format!("bytes={}", compressed.len());
        let detail = scan.records[0].detail.as_deref().unwrap_or_default();
        assert_eq!(
            detail.split(';').collect::<Vec<_>>(),
            ["uncompressed-bytes=67108864", expected_bytes.as_str(), "compressed"]
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn compressed_frame_with_declared_size_over_the_limit_is_skipped() {
        // 宣言解凍後サイズだけが上限超（実解凍量は小さい）。仕様どおり宣言値でも弾き、
        // 展開せずに上限打ち切りを立てる。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"tiny").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = ((MAX_VALUE_BYTES + 1) as u32).to_be_bytes().to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v23(b"TIT2", 0x80, &payload);
        let scan = scan(&tag(3, 0, &frame));
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].body.is_empty());
        let expected_bytes = format!("bytes={}", compressed.len());
        let detail = scan.records[0].detail.as_deref().unwrap_or_default();
        assert_eq!(
            detail.split(';').collect::<Vec<_>>(),
            ["uncompressed-bytes=67108865", expected_bytes.as_str(), "compressed"]
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn v24_compressed_frame_with_declared_size_over_the_limit_is_skipped() {
        // 2.4 の DLI（Data Length Indicator）も宣言解凍後サイズとして上限確認に使う。
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"tiny").unwrap();
        let compressed = encoder.finish().unwrap();
        let mut payload = synchsafe(MAX_VALUE_BYTES + 1).to_vec();
        payload.extend_from_slice(&compressed);
        let frame = frame_v24(b"TIT2", 0x09, &payload);
        let scan = scan(&tag(4, 0, &frame));
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].body.is_empty());
        let expected_bytes = format!("bytes={}", compressed.len());
        let detail = scan.records[0].detail.as_deref().unwrap_or_default();
        assert_eq!(
            detail.split(';').collect::<Vec<_>>(),
            ["uncompressed-bytes=67108865", expected_bytes.as_str(), "compressed"]
        );
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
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
