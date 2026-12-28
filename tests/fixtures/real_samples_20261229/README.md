# 実サンプル由来ゴールデンフィクスチャ（2026-12-29 生成）

ComfyUI core ノードの実出力をそのままコピーしたフィクスチャ。内容は変更していません。

## 生成条件

- 生成環境: ComfyUI 0.46.0（core ノードのみ使用）
- 動画: `SaveVideo`（format: mp4 / mov / mkv / webm / webm）
- 音声: `SaveAudioAdvanced`（format: mp3 / flac / opus）
- エンコーダ / mux: ffmpeg Libavformat `Lavf63.1.102`
- 入力: 空入力の最小ワークフロー（動画は `EmptyImage`→`CreateVideo`→`SaveVideo`、
  音声は `EmptyAudio`→`SaveAudioAdvanced`）。自由記述のプロンプト文字列は含みません。
- `golden_*` 7 件: `extra_pnginfo` あり（prompt と workflow の両方を保持）
- `realsample_*` 2 件: `extra_pnginfo` なし（prompt のみ。mp4 と opus を代表として収録）
- Opus: ストリーム側の `OpusTags` にコメントが入ります（`golden_*` は prompt と workflow、
  `realsample_*` は prompt のみ）。

## 内容とハッシュ（SHA-256）

| ファイル | 内容 | SHA-256 |
|---|---|---|
| `golden_SaveVideo_mp4_00001_.mp4` | SaveVideo mp4（prompt/workflow/encoder、mdta keys/ilst） | `b2f7e660f98dfef19357dbcd4d9fcb16f017dc4c890c4b3a72adac890eee595f` |
| `golden_SaveVideo_mov_00001_.mov` | SaveVideo mov（同上） | `25ce4ff46f2393375453a8d8f766c28fb70ffbdff1a8de1999cb630006a8e130` |
| `golden_SaveVideo_mkv_00001_.mkv` | SaveVideo mkv（Matroska Tags 大文字キー＋Segment Info） | `a327cf690f725c882f14c74bf9409c3362d9eb735e76dd95235d56828727a1e6` |
| `golden_SaveVideo_webm_00001_.webm` | SaveVideo webm（同上） | `867cb63f3dcdc64b0eee0f1a5791351ff28296989288c460ab6f1a20cf5b4237` |
| `golden_SaveAudioAdvanced_mp3_00001.mp3` | SaveAudioAdvanced mp3（ID3v2.4 TXXX＋TSSE） | `7727349f4d6a33c96de7b5350142ce4d0160d1f1add2ecc0a406379385ef70a2` |
| `golden_SaveAudioAdvanced_flac_00001.flac` | SaveAudioAdvanced flac（Vorbis comment＋vendor） | `b160fc79b3e30de46616044eb42571a698ab9b5fb3bfd62643129170c72e3d06` |
| `golden_SaveAudioAdvanced_opus_00001.opus` | SaveAudioAdvanced opus（OpusTags に prompt/workflow/encoder） | `f45d8e65fc5c4fb3f338dd270a63319c68bbe192000aae1a5dd27618d2a3bdf6` |
| `realsample_SaveVideo_mp4_00001_.mp4` | SaveVideo mp4（prompt のみ、extra_pnginfo なし） | `c07c2d903497e0dca0eb21e48fc879667f118e5a16ab384e94d3ed08389e2fb0` |
| `realsample_SaveAudioAdvanced_opus_00001.opus` | SaveAudioAdvanced opus（prompt のみ、extra_pnginfo なし） | `4287afa0fd962f3d12a03a3f3727d9ecb0fe8be4fb5e3cf0db6a2e26cf45ad28` |

テストは `tests/real_samples.rs`。本文（prompt/workflow の JSON）はテストに引用せず、
形式・Source・レコード数・キー順・ラベル・detail・JSON グラフ構造だけを固定します。
