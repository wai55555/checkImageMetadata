# fast_meta

PNG、JPEG、WebP から AI 画像生成のプロンプトや生成情報を抽出する CLI です。入力は1ファイルで、メタデータを人間可読テキストとして標準出力に表示します。

3.0.0 で動画（MP4 / MOV / M4A、WebM / MKV）、音声・音楽（FLAC、Ogg Opus / Vorbis、MP3、WAV、AIFF）、アニメーション GIF を追加しました。

## 対応形式

- **PNG**: `tEXt`、`zTXt`、`iTXt`、`eXIf`、XMP、IEND 後の trailing data、Stealth PNG Info
- **JPEG**: EXIF/TIFF、XMP と Extended XMP、COM コメント、APP13/IPTC Caption
- **WebP**: EXIF/TIFF、XMP

### 動画・音声・音楽・アニメーション GIF（3.0.0）

- **MP4 / MOV / M4A**: `moov/udta/meta` の mdta `keys`/`ilst`、`ilst` 直下の ©xxx 項、freeform 項（`----`）、`meta` の外にある旧式 `udta` の国際テキスト、XMP（`udta/XMP_` と XMP 用 uuid atom）
- **WebM / MKV**: `Segment/Tags`→`Tag`→`SimpleTag`。SeekHead があれば `Tags` へ直接ジャンプし、Cluster はサイズで読み飛ばします。unknown-size の Cluster／Segment は構造的終端で後続要素へ進み、それでも届かない場合だけ `Tags` 要素 ID のバイト走査で回収します（回収したレコードは `av-fallback-unproven` 付き）
- **FLAC**: `VORBIS_COMMENT` ブロック（vendor 文字列も `vendor` レコードとして保持）。PICTURE ブロックは中身を読まず存在＋バイト長のみ。先頭に ID3v2 タグが前置された FLAC は両方を読みます
- **Ogg Opus / Vorbis**: OpusTags / Vorbis コメントヘッダ。シリアル番号ごとにパケットを組み立て、連結（chained）を含む全ストリームを走査します（`detail` の `stream=<連番>` で区別）
- **MP3**: ID3v2（2.2 / 2.3 / 2.4）。生成キーは TXXX フレーム（description＝キー名）から読みます
- **WAV**: `LIST INFO` の各項目、`bext` の Description と CodingHistory、`id3 `/`ID3 ` チャンク。`RF64`／`BW64` は `ds64` チャンクでサイズを読み替えます
- **AIFF**: `ID3 ` チャンクのみ
- **GIF**: Comment Extension（複数可）と XMP Application Extension（`XMP DataXMP` の raw パケット＋マジックトレーラ）

いずれも本文は raw のまま返し、生成元の判定は行いません。キーの表記揺れはラベル付けの照合にだけ使い（Vorbis comment と Matroska Tags は大文字小文字を区別しない）、登録外のキーもレコードとして返します。

PNG の登録対象キーワードには A1111/Forge (`parameters`)、ComfyUI (`prompt`, `workflow`, `generation_data`)、NovelAI (`Description`, `Comment`)、SwarmUI、InvokeAI が含まれます。XMP から dc:description、exif:UserComment、xmp:CreatorTool、IPTC `AIPromptInformation`／`DigitalSourceType` を抽出します。

抽出層は本文を合成・置換しません（Draw Things 形式かどうかの判定は利用側で行います）。JPEG COM には A1111 形式であることを示す構造化された印を `RecordView.detail`（`a1111-both-markers`／`a1111-one-marker`）で付けます。表示層も生成元を推定したラベル付け直しは行いません。

## 使い方

```text
fast_meta [--strict] [--stealth <auto|always|never>] <image_file>
```

```powershell
.\fast_meta.exe image.png
.\fast_meta.exe --strict image.png
.\fast_meta.exe --stealth always image.png
```

- `--stealth auto` は既定値です。生成内容／生成パラメータを担うレコード（`parameters`、`prompt`、`workflow`、`Comment`、`Description`、`UserComment`、`ImageDescription`、COM、XMP の `description`／`AIPromptInformation`／`DigitalSourceType` 等）が1件も無いときだけ Stealth PNG Info を調べます。`Software`／`Title`／`Source`／XMP `CreatorTool`、IPTC Caption のような付随情報だけの画像では検査します。
- `--stealth always` は通常メタデータと Stealth の両方を調べます。
- `--stealth never` は Stealth の検査を行いません。
- `--strict` は PNG の IDAT 列を含む全チャンクを走査します。

既定の高速 PNG 走査では、連続する IDAT チャンクの間に置かれたテキストチャンクは検出しません（既知の制約 D-17）。この配置のテキストを調べるには `--strict` を指定してください。

Stealth PNG は非インターレースのカラータイプ 2 / 4 / 6、8bit / 16bit を対象とします。Adam7 インターレースには対応していません。

## 抽出の堅牢性（2.3.0）

- 壊れた1単位（TIFF のエントリ、PNG のチャンク、XMP の局所破損）が、後ろにある本物の
  メタデータを落とさない（fail-soft）。
- PNG の最終手段（Stage C step 4）で、IEND 到達も CRC の接続証明も無いまま得たレコードは
  `Source::PngUnproven` として隔離する。分類側では「弱い証拠」として扱い、単独では
  確定に使わないこと（`Source::Trailing` と同じ扱い）。
- XMP は UTF-16（BOM 付き BE／LE）のパケットも読む（UTF-32 は対象外）。局所破損があっても
  破損前のフィールドは返し、複数の `rdf:Description` がある場合は主対象
  （`rdf:about=""`）のフィールドを優先する。
- WebP は RIFF サイズの範囲内だけを歩き、`Exif\0\0` プレフィクス付きの EXIF も読む。

## キーと役割の照会

`fast_meta::av_keys` は動画・音声の対象キー登録表です。登録表は回収のホワイトリストではなく、キー→役割の照会に使います。登録外のキーもレコードとして返ります。

- `role_of(key)`: 完全一致で役割（`AvKeyRole::Generation` / `Workflow` / `Ancillary` / `Unregistered`）を返します（mdta キー・ID3 フレーム用）
- `role_of_ignore_ascii_case(key)`: 大文字小文字を区別せず役割を返します（Vorbis comment・Matroska Tags 用。ラベル付けの照合だけで、大文字小文字違いのタグを畳みません）

利用側はレコードのラベル文字列から役割を推測せず、この照会で分類してください。

## ライブラリとして使う

`fast_meta` は CLI とライブラリの両方を提供します。レコードは mmap の生存期間内に
コールバックで渡されるため、保持する場合は `on_record` の中で所有化してください。

```toml
[dependencies]
fast_meta = { git = "https://github.com/wai55555/checkImageMetadata", tag = "v3.0.0" }
```

```rust
use fast_meta::{scan_file, RecordSink, RecordView, ScanOptions};

struct PrintSink;

impl RecordSink for PrintSink {
    fn on_record(&mut self, record: &RecordView<'_>) {
        println!("{}: {}", record.label, record.body);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let outcome = scan_file(
        std::path::Path::new("image.png"),
        &ScanOptions::default(),
        &mut PrintSink,
    )?;
    if outcome.format.is_none() {
        eprintln!("unsupported format");
    }
    Ok(())
}
```

`scan_file` の戻り値が `Ok` で `format == None` の場合は未対応形式です。
入出力エラーは `Err(ScanError::Io(..))` で返ります。

動画・音声・音楽・GIF では、`ScanOutcome.completion`（`ScanCompletion::Complete` / `Incomplete`）と
`ScanOutcome.incomplete_reason`（`ScanIncompleteReason`）でスキャンの完了状態を判定できます。

## サイズ上限

- `tEXt` 本文: 明示的な上限なし
- `zTXt` / 圧縮 `iTXt`: 解凍後 64 MB / チャンク
- XMP パケット: 16 MB（REQ-EXT-12: 資源保護のため維持する仕様。上限超過のパケットは
  「その担体が 0 件」になる。切り捨てて部分的に読む方式は、構造検証ができず
  fail-open を招くため採用しない）
- EXIF ブロック: 16 MB（同上）
- Stealth PNG: 最大寸法 16,384、解凍後 512 MB、ペイロード 8 MB、IDAT 合計 512 MB
- IEND 後の trailing data: 先頭 1 MB を走査

動画・音声・音楽・GIF の共通上限（3.0.0）:

- メタデータブロック1個: 64 MB（`ilst` 全体、Vorbis comment 全体、ID3 タグ全体、`Tags` 要素全体、GIF コメント全体、WAV の INFO リスト／bext）。超過したブロックはスキップし、他のブロックは続行します
- 単一タグ値: 64 MB
- ブロックあたりのタグ件数: 4096 件（超過分は打ち切り）
- ファイルあたりのレコード総数: 16384 件
- 入れ子の深さ: ISOBMFF 16、EBML 16（RIFF は入れ子コンテナを読まないため該当なし）
- ヘッダ辿りの歩数（atom / element / chunk）: 1,000,000 回
- フォールバックの候補試行: 16 件
- キー・detail 複製上限: ID3（同一ファイル内の複数タグ・チャンクで共有）、ISOBMFF `ilst`（同一 `meta` 内で共有）、Matroska `Tags`（同一ファイル内で共有）で label/keyword と detail トークンの複製総量を 64 MB（最初の 1 レコードは例外、複製コスト 0 は予算消費なし）
- 未完理由の優先順位: `structure-unresolved` > `limit-reached` > `fallback-failed`
- Ogg: 走査バイト数 64 MB、連結後のパケット 64 MB（ページ数の上限は設けない）
- XMP パケットは上記のとおり 16 MB です

## 未完（スキャン未確定）の表示

動画・音声・音楽・GIF では、対象メタデータの打ち切り・スキップ・復旧経路での回収が起きた
場合に「未完」を返します。CLI はその場合だけ、当該ファイルの出力ブロックの末尾に理由付きの
1行を出します。

```text
(Scan incomplete: structure-unresolved)
```

- 理由定数: `structure-unresolved`（構造の未解決。復旧経路での回収を含む）、`limit-reached`（上限による打ち切り）、`fallback-failed`（フォールバックでも到達できず）
- 終了コードは従来どおり 0 です（未完はエラーではありません）
- 対象でない構造の通常の読み飛ばし（MP4 の `mdat`、FLAC の STREAMINFO、WAV の `data` チャンク、GIF の画像データ等）では未完を立てません
- 既存画像形式（PNG / JPEG / WebP）は常に完了で、この行は出ません

## 未実装（既知の制限）

- **C2PA**: 実装していません。`Source::C2pa` は enum の予約に留まり、C2PA の生成宣言
  （`trainedAlgorithmicMedia` 等）だけを持つ画像は、現行ではどのレコードも生成されません
  （分類は空振りする）。対応済みと誤認させる表示は行いません。
- **PNG の 16 MB 超 XMP／EXIF**: 上記のとおり 0 件（仕様）。
- **WAV は汎用タグのみ（P1）**: WAV は汎用タグ（`LIST INFO` / `bext` / `id3 ` チャンク）を読みますが、生成キー（`prompt` / `workflow`）の格納は保証していません（2026-12-29 の仕様 Q5 裁定で「汎用タグのみ・P1」へ格下げ。生成キーの実在は未確認のままです。`id3 ` チャンク経路の実物が現れたら再判定します）。
- **動画・音声・音楽・GIF の実サンプル検証**: ComfyUI core `SaveVideo`（MP4 / MOV / MKV / WebM）と `SaveAudioAdvanced`（MP3 / FLAC / Opus）は実サンプル由来のゴールデンフィクスチャ（`tests/fixtures/real_samples_20261229/`）で固定しています。VHS の MP4、WAV セーバー実物、MooshieUI 形式の GIF は実物未入手のため合成フィクスチャのみです（詳細は `doc/release-v3.0.0.md`）。

## ビルド

```powershell
cargo build --release
```

既定では高速な `zlib-ng` backend を使用します。ビルド環境に C コンパイラがなく `zlib-ng` をビルドできない場合は、純 Rust の `miniz_oxide` backend を選択できます。

```powershell
cargo build --release --no-default-features --features portable-zlib
```

## ライセンス

MIT

## 外部ツールとの照合

ExifTool が利用できる場合は、同じ画像に対して次を実行して出力を比較できます。

```text
exiftool -G1 -a -s <image_file>
```
