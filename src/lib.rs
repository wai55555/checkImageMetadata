//! fast_meta のライブラリ API。
//!
//! 抽出結果は [`RecordSink`] へコールバックで渡される。レコードは入力ファイルの
//! mmap からの借用を含み得るため、借用はコールバック呼び出し中のみ有効である。

pub mod av_keys;
pub mod extract;
pub mod flac;
pub mod gif;
pub mod id3;
pub mod isobmff;
pub mod jpeg;
pub mod keywords;
pub mod matroska;
pub mod ogg;
pub mod output;
pub mod png;
pub mod record;
pub mod riff;
mod shift_jis;
pub mod tiff;
mod vorbis_comment;
pub mod xmp;

pub use av_keys::{AvKeyEntry, AvKeyRole};
pub use extract::{
    extract_to_writer, extract_to_writer_with_diagnostics, scan_file, Format, RecordSink, ScanError,
    ScanOptions, ScanOutcome, ScanCompletion, ScanIncompleteReason, StealthPolicy,
};
pub use record::{
    RecordView, Source, AV_FALLBACK_UNPROVEN, JPEG_COM_A1111_BOTH_MARKERS, JPEG_COM_A1111_ONE_MARKER,
};
