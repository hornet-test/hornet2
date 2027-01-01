# 変更履歴

## 0.5.0

失敗や遅さの原因を調べやすくしたリリースです。サービス側のトレースとつなぎ、結果を 1 つの HTML ファイルで残せます。

### 追加

- `hornet run`: すべてのリクエストに W3C の `traceparent` ヘッダーを付け、結果にトレース ID を出します。失敗したステップから、サービス側に残ったトレースを探せます。**これまで付いていなかったヘッダーが届くようになります。** `--no-traceparent` で止められます
- `hornet run --html FILE`: すべてのステップとリクエスト・応答を、1 つの HTML ファイルに書き出します。認証情報は伏せます。GitHub Action では `html` で指定します
- `hornet load --html FILE`: 負荷試験の結果を、推移のグラフと表を入れた 1 つの HTML ファイルに書き出します
- `hornet load --trace-sample-rate 1%`: 一部の反復に `traceparent` を付け、失敗したリクエストと遅いリクエストのトレース ID を出します。`--trace-url` と `--otlp-endpoint` も使えます
- `hornet run --otlp-endpoint URL`: 実行結果を OpenTelemetry のスパンとして送ります。サービス側のスパンは、リクエストを送ったステップの下につながります。**環境変数 `OTEL_EXPORTER_OTLP_ENDPOINT` があれば、指定しなくても送ります**（`OTEL_TRACES_EXPORTER=none` で止められます）
- `hornet run`: 応答時間を DNS・TCP・TLS・応答待ち・受信に分けて、HTML・JSON・HAR に出します
- `hornet load`: 同じ内訳を、全体・ステップごと・時間ごとに集計します
- `hornet run --trace-url URL`: 結果のトレース ID を、Jaeger などの画面へのリンクにします
- `hornet run` / `hornet load`: 失敗した条件に、式の実際の値を出します。**応答の本文の先頭も表示するので、CI のログに応答の値が残ります**（認証情報は伏せます）
- `hornet load --html`: 失敗の原因ごとに、リクエストと応答の見本を 3 件まで載せます
- HTML レポート: 失敗したリクエストを送り直す `curl` のコマンドを載せます。認証情報は環境変数にします

### 修正

- `hornet import har` / `hornet record`: トレース用のヘッダー（`traceparent`・`baggage`・`x-datadog-*` など）をステップに残しません

## 0.4.0

同じ Arazzo で負荷試験もできるようにしたリリースです。

### 追加

- `hornet load`: ワークフローを繰り返し実行して負荷をかけ、ステップごとの応答時間・失敗の原因・時間ごとの推移を出します
  - 負荷の形: 同時実行数（`--vus`）、1 秒あたりの開始数（`--rate`）、段階的な増減（`--stage`）。複数のワークフローは `-w ID=重み` か、記録した通信の比率（`--mix-from`）で混ぜます
  - 利用者の再現: 利用者ごとの入力（`--data`）、重複しない値（`--unique`）、ログインの使い回し（`--once`）、操作の間の待ち時間（`--think-time`）
  - 合否: `--threshold 'p95<500ms'` のような条件で決め、満たさなければ終了コード 1 を返します。失敗率（`errors`）の条件がなければ、失敗が 1 件でもあると 1 です。Ctrl-C で止めても、そこまでの結果を出します
- `hornet run`: 応答の Content-Type と JSON のスキーマを OpenAPI の記述と照合します。**これまで成功していたワークフローが失敗することがあります。** `--no-schema-check` で以前の動作に戻せます
- `--no-additional-properties`: 上の照合で、スキーマにないプロパティのある応答も失敗にします（`hornet load` では `--schema-check` と一緒に使います）
- `hornet load --schema-check`: 負荷試験でも同じ照合をします（既定ではしません）
- `hornet run --timeout`: 応答を待つ時間の上限です。既定は 60 秒です（ステップの `timeout` が優先）。**これまでは上限なしで待っていました**
- `multipart/form-data` のフォームを送れます。`hornet import har` / `hornet record` も、ファイルを含まないフォームなら項目を残します
- `hornet import har --keep-pages` / `hornet record --keep-pages`: 後のリクエストが値を使わない HTML ページの表示も、ステップとして残します。画面を返すアプリの負荷試験に使えます
- `hornet import har` / `hornet record`: パスワードと一緒に送ったログイン名（`username`・`email` など）を入力にします。`hornet load --data` で利用者ごとに変えられます。**作り直したワークフローでは `-i` で渡す必要があります**

### 修正

- `hornet record` / `hornet run --har`: multipart のフォームに含まれるパスワードなどの項目を、HAR で伏せます
- `hornet import har` / `hornet record`: GET で受け取るイベントストリーム（`text/event-stream`）をステップにしません。終わらない応答を待って、`hornet run` が止まったままになっていました
- `hornet run`: 応答の前に接続が切れた GET・HEAD・OPTIONS・TRACE を 1 回だけ送り直します。送信の失敗には、接続拒否や証明書の誤りなどの原因を表示します
- `hornet import har` / `hornet record`: 値が null のことも文字列のこともある項目のスキーマが、null を許していませんでした。以前のバージョンで作った OpenAPI は、スキーマ検査で失敗することがあるので作り直してください
- OpenAPI の Path Item が別ファイルへの `$ref` のとき、その中の相対的な `$ref` を元のファイルの位置からたどります

### 既知の制限

- `hornet load` は 1 台から負荷をかけます。複数台での実行には対応していません
- `hornet load` は応答の本文をメモリーに置きます。大きな応答を多くの VU で受けると、その分のメモリーを使います
- ファイルを含む multipart は送信も取り込みもできません。`hornet record` は WebSocket を記録しません
- 取り込んだファイルには、つなげなかった ID が固定値のまま残ることがあります。書き込みのある環境で実行する前に確かめてください

## 0.3.0

実際の通信から Arazzo を作る機能を揃えたリリースです。

### 追加

- `hornet record`: 記録プロキシを通した通信から Arazzo・OpenAPI・HAR を作ります。ブラウザを通らないアプリや既存のテストの通信も記録できます
- `hornet run --har FILE`: 実行した通信を HAR に書き出します。認証情報は伏せます
- `hornet run`: OpenAPI 3.2 の `query`（QUERY メソッド）の操作を実行できます。`import har` は QUERY を含むとき OpenAPI 3.2.0 で書き出します

### 改善

- `hornet import har`: つなげる値が増えました
  - 一覧の ID（`items[0].id` から `productId`）、`data` などに包まれた応答、JSON:API
  - `number`・`slug`・`key` で指す URL、楽観ロックの `version`、本文で番号を指す issue
  - `bookingid` のような小文字だけの ID、`entry_ids` や `keys` にまとめて送る ID
- `hornet import har`: 誤ったつなぎを減らしました。無関係な長い数値や日時はつながず、`number` と `id` が同じ値のときは、URL に `number` を使います
- `hornet run`: 応答の本文を必要なところだけ読むようにし、大きな JSON の応答を速く処理します

### 既知の制限

- 取り込んだファイルには、つなげなかった ID が固定値のまま残ることがあります。書き込みのある環境で実行する前に確かめてください
- `memos/abc` のように URL の 2 区切りにまたがる名前はつなげません
- `hornet record` は WebSocket を記録しません。ファイルのアップロード（multipart）は取り込めません
- 負荷試験（`hornet load`）と応答のスキーマ検査はまだありません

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
