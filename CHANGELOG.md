# 変更履歴

## 未リリース

- `hornet import har`: 一覧の ID（`items[0].id` から `productId`）、`data` などに包まれた応答、JSON:API、`number`・`slug`・`key` で指す URL、楽観ロックの `version` もつなぐようにしました。無関係な長い数値はつながなくなりました

## 0.2.0

Arazzo ワークフローを CI で実行する Rust 製の単一バイナリとして作り直した最初のリリースです。
以前の Web UI・エディタ・k6 変換は含みません（`v0.1-legacy` タグに残しています）。

### できること

- `hornet validate`: Arazzo 1.0.x / 1.1.x の文書を検査します
- `hornet run`: OpenAPI の operation を解決して HTTP ステップを順に実行します
  - 実行時式、successCriteria（simple・regex・jsonpath）、outputs
  - onSuccess / onFailure（goto・retry・end）、ネストしたワークフロー
  - Redocly Respect の `x-security` と `x-operation`。認証スキームと Path Item の `$ref` は、同じ文書とローカルファイルをたどります
  - `x-cookie-jar` と `x-from-cookie`（hornet の拡張）で、Cookie のセッションと CSRF トークンを引き継ぎます
  - テキスト・JSON・JUnit XML で結果を出し、失敗があれば終了コード 1 を返します
- `hornet import har`（開発途中）: HAR キャプチャから、ステップ間のデータ依存を推定した Arazzo と OpenAPI を作ります
- GitHub Action（`uses: hornet-test/hornet2@v0.2.0`）

### 既知の制限

- 負荷試験（`hornet load`）、実行結果の HAR 出力、応答のスキーマ検査はまだありません
- successCriteria の xpath、AsyncAPI のステップ、`x-security` の digest と mTLS には対応していません
- 画面でのログインや Cookie のセッションを取り込んだファイルは、Redocly Respect では動きません
