# fast_meta v3.0.0

**メジャーリリースです。** 対応形式に動画（MP4 / MOV / M4A、WebM / MKV）、音声・音楽（FLAC、
Ogg Opus / Vorbis、MP3、WAV、AIFF）、アニメーション GIF を追加しました。既存の画像形式
（PNG / JPEG / WebP）の抽出・CLI 出力は変えていません。

AI メタデータを残らず収集するという目的に合わせ、対象メタデータブロック内のキーは登録外も
含めてレコード化し、登録表は「回収の取捨」ではなくラベルと役割（生成／workflow／付随）の
付与に使います。本文の解釈・合成・置換は行いません。

## ハイライト

### 1. 対応形式の追加

| 形式 | 読む対象 | `Source` |
|---|---|---|
| MP4 / MOV / M4A | `moov/udta/meta` の mdta `keys`/`ilst`、`ilst` 直下の ©xxx、freeform 項、旧式 `udta` の国際テキスト、XMP（`udta/XMP_`／XMP 用 uuid atom） | `Mp4Meta` / `Mp4Legacy` / `Mp4Xmp` |
| WebM / MKV | `Segment/Tags`→`Tag`→`SimpleTag`（入れ子可）、Segment `Info` の Title／MuxingApp／WritingApp | `MatroskaTag` |
| FLAC | `VORBIS_COMMENT`（vendor もレコード化）、PICTURE は存在＋バイト長のみ、前置 ID3v2 タグ | `FlacComment` / `Id3` |
| Ogg Opus / Vorbis | OpusTags / Vorbis コメントヘッダ（連結ストリームを全て走査、`stream=<連番>`） | `OggComment` |
| MP3 | ID3v2 2.2 / 2.3 / 2.4（TXXX をキーとして読む、末尾フッタ配置、圧縮フレームの解凍） | `Id3` |
| WAV | `LIST INFO`、`bext`（Description／CodingHistory）、`id3 `／`ID3 ` チャンク、`RF64`／`BW64` の `ds64` | `RiffInfo` / `Id3` |
| AIFF | `ID3 ` チャンクのみ | `Id3` |
| GIF | Comment Extension（複数可）、XMP Application Extension（`XMP DataXMP`） | `GifComment` / `GifXmp` |

- 形式判定はマジックバイトで行い、拡張子に依存しません（`ftyp` の major brand で MP4／MOV／M4A、
  EBML の DocType で WebM／MKV、RIFF のフォームタイプで WAV、`FORM`＋`AIFF` で AIFF、
  `GIF87a`/`GIF89a` で GIF、ID3 ヘッダまたは MPEG フレーム同期で MP3）。
- フォームタイプが `AVI ` の RIFF は対象外です（形式もレコードも返しません）。
- 主経路で触れるのはコンテナヘッダとメタデータブロックだけで、メディア本体（`mdat`、Cluster、
  `data` チャンク、画像データ）には触れません。構造だけでは届かない配置はフォールバック
  （`moov` シグネチャ探索、Matroska の `Tags` 要素 ID 走査、GIF の再同期、壊れた ID3 タグサイズ
  からの `fLaC` 探索）で回収し、回収したレコードには `av-fallback-unproven` を付けます。

### 2. データモデルと API の拡張（メジャー変更）

- `Source` に10値追加: `Mp4Meta` / `Mp4Legacy` / `Mp4Xmp` / `MatroskaTag` / `FlacComment` /
  `OggComment` / `Id3` / `RiffInfo` / `GifComment` / `GifXmp`。
- `Format` に12値追加: `Mp4` / `Mov` / `M4a` / `Mkv` / `Webm` / `Flac` / `Mp3` / `Opus` /
  `Vorbis` / `Wav` / `Aiff` / `Gif`。`Format::name()` を追加（CLI 見出し用）。
- `ScanOutcome` に完了状態を追加: `completion`（`ScanCompletion::Complete` / `Incomplete`）と
  `incomplete_reason`（`ScanIncompleteReason`）。既存画像形式は常に `Complete` です。
- `av_keys` を公開: `role_of` / `role_of_ignore_ascii_case` / `lookup` / `normalize_mdta_name` /
  `label_and_keyword`。役割は `AvKeyRole`（`Generation` / `Workflow` / `Ancillary` /
  `Unregistered`）。
- `AV_FALLBACK_UNPROVEN`（`"av-fallback-unproven"`）を公開。復旧・フォールバック経路で得た
  レコードの `detail` 先頭に付きます。利用側はラベルではなくこの値で判定してください。
- `#[non_exhaustive]` は付けていません。`Source` / `Format` を網羅 `match` しているコードは
  追加が必要です（コンパイルエラーで検出できます）。

### 3. CLI

- 見出しは既存の流儀に形式名を足しただけです（例: `=== MP4 File: <path> ===`、
  `=== FLAC File: <path> ===`）。引数は不変です。
- 未完のときだけ、当該ファイルの出力ブロック末尾に理由付きの1行を出します。

```text
(Scan incomplete: structure-unresolved)
```

  理由定数は `structure-unresolved` / `limit-reached` / `fallback-failed` です。終了コードは
  従来どおり 0（未完はエラーではありません）。既存画像形式ではこの行は出ません。

### 4. 上限（§6.4.0）

メタデータブロック1個 64 MB（XMP パケットのみ従来どおり 16 MB）、単一タグ値 64 MB、ブロック
あたりのタグ件数 4096、ファイルあたりのレコード総数 16384、入れ子の深さは ISOBMFF 16／EBML 16／
RIFF 8、ヘッダ辿りの歩数 1,000,000、フォールバックの候補試行 16 件、Ogg は走査バイト数 64 MB と
連結後のパケット 64 MB。上限超過・打ち切りが起きた場合は必ず未完を立てます。

## 互換性・注意（v2.3.0 からの差分）

**ライブラリ利用者向け**

- `Source` に10値、`Format` に12値を追加しました。網羅 `match` を持つコードは追加が必要です。
- `ScanOutcome` にフィールドが増えました。構造体リテラルで全フィールドを書いているコードは
  `..ScanOutcome::default()` などで補う必要があります。
- `Format` を返す判定に動画・音声・音楽・GIF が加わりました。従来「未対応形式」だった入力が
  形式付きで返ることがあります。

**CLI 利用者向け**

- 引数は不変です。
- 動画・音声・音楽・GIF の入力で、見出しの形式名と未完行が増えます。既存画像形式の出力は
  変わりません。

## 既知の制限

- **実サンプル検証は未完です**。次の実物はユーザー提供待ちで、いずれも合成フィクスチャでの
  確認に留まっています。合成フィクスチャでの確認を実サンプル検証済みとは扱っていません。
  - ComfyUI SaveVideo の MP4（棚卸し表 #8）／VHS の MP4（#9）
  - ComfyUI SaveVideo・SaveWEBM の WebM（#12）
  - ComfyUI SaveAudioAdvanced の MP3（#5）／Opus（#3 は経路実測のみ）
  - WAV セーバー実物（#14。WAV は 2026-12-29 の Q5 裁定で汎用タグのみ・P1 へ格下げ済み。実物は未入手）
  - MooshieUI 形式の GIF（#15 は合成のみ）
- **WAV は汎用タグのみ・P1 です（2026-12-29 の Q5 裁定。履歴としての経緯も記載）**。v3.0.0
  リリース時点では生成キーの実在確認を条件付きとしていましたが、ffmpeg 経路で生成キーが残らない
  こと（実測）・実サンプルに WAV がないこと・WAV セーバー実物が未入手で `id3 ` チャンク経由の
  生成キーを確認できなかったことから、仕様 Q5 は「汎用タグのみ・P1」へ格下げとなりました。
  抽出自体（`LIST INFO` / `bext` / `id3 ` チャンクを読む）は現行のままです。`id3 ` チャンク
  経路の実物が現れたら再判定します。
- **上限の境界テストは主要な経路を固定しています**。ブロック 64 MB、単一タグ値 64 MB
  （圧縮フレームの展開上限）、タグ件数 4096、レコード総数 16384、入れ子の深さ
  （ISOBMFF 16 / EBML 16）、ヘッダ歩数 1,000,000、フォールバック候補 16 件を専用テストで
  固定しています。GIF のレコード総数上限はコメント件数上限（4096）のため到達せず、
  Vorbis comment の単一タグ値上限はブロック上限（64 MB）のため到達せず、RIFF の入れ子の深さ
  上限は LIST INFO の1段のみのため該当しません。
- **C2PA** は引き続き未実装です（`Source::C2pa` は予約のみ）。
- **AVI** は対象外です（2026-12-07 の決定）。

## アップグレード

```toml
[dependencies]
fast_meta = { git = "https://github.com/wai55555/checkImageMetadata", tag = "v3.0.0" }
```

## 検証

- `cargo test`（既定の `zlib-ng` backend）と `cargo test --no-default-features --features portable-zlib`:
  いずれも全件成功
  - ライブラリ単体テストと統合テストの合計はリポジトリの `cargo test` 出力を参照
- 既存画像形式（PNG / JPEG / WebP）のゴールデン期待値は変更していません。新形式は新規ケースの
  追加のみです。
- 破損・切り詰め・未知バイトを含むフィクスチャで、panic しないことをテストで固定しています。

タグ: `v2.3.0` → **`v3.0.0`**
