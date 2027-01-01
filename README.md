# hornet2

[![Rust CI](https://github.com/hornet-test/hornet2/actions/workflows/rust.yml/badge.svg)](https://github.com/hornet-test/hornet2/actions/workflows/rust.yml)
[![codecov](https://codecov.io/gh/hornet-test/hornet2/graph/badge.svg?token=ZQGM9L3JNE)](https://codecov.io/gh/hornet-test/hornet2)

**Arazzo ワークフローを、そのまま API テストと負荷試験にする Rust 製の単一バイナリ。**

> 2027 年に向けて作り直し中です。以前の Web UI・エディタ・k6 変換は
> `v0.1-legacy` タグに残しています。

## 目指すもの

| | 内容 | 予定 |
| --- | --- | --- |
| 実行 | `hornet run` で Arazzo を実行し、JSON・JUnit で結果を出す | v0.2 |
| キャプチャから生成 | `hornet import har` で HAR から、`hornet record` で記録プロキシから、ステップ間のデータ依存まで推定した Arazzo と OpenAPI を作る | v0.3 |
| 負荷試験 | 同じ Arazzo を `hornet load` で VU 数・RPS を指定して流す | v0.4 |
| トレース連携 | `traceparent` を付けて送り、失敗したステップからバックエンドのトレースへ飛ぶ。結果は HTML レポートでも残す | v0.5 |

機能テストだけなら [Redocly Respect](https://redocly.com/docs/cli/commands/respect) で十分です。
hornet2 は Respect で動く Arazzo をそのまま受け付け、その先の「キャプチャ」「負荷」「観測」を担います。

## インストール

[Releases](https://github.com/hornet-test/hornet2/releases) から、使っている環境の
`hornet-<target>.tar.gz` を取得して展開します（Linux / macOS、x86_64 / arm64）。

```bash
target=x86_64-unknown-linux-musl   # aarch64-unknown-linux-musl, aarch64-apple-darwin, x86_64-apple-darwin
curl -fsSL "https://github.com/hornet-test/hornet2/releases/download/v0.5.0/hornet-$target.tar.gz" | tar xz
./hornet-$target/hornet --version
```

ソースからは `cargo install --locked --git https://github.com/hornet-test/hornet2 --tag v0.5.0 hornet-cli` で入ります。
変更点は [CHANGELOG.md](CHANGELOG.md) にあります。

## いま使えるもの

```bash
hornet validate my-workflows.arazzo.yaml
hornet validate --format json --strict *.arazzo.yaml
hornet run my-workflows.arazzo.yaml -i username=alice -i 'tags=["a"]'
hornet run my-workflows.arazzo.yaml -w login --base-url http://localhost:8080 --format json
hornet run my-workflows.arazzo.yaml --format junit > report.xml
hornet run my-workflows.arazzo.yaml --har run.har
hornet run my-workflows.arazzo.yaml --html report.html --trace-url 'http://localhost:16686/trace/{traceId}'
hornet import har capture.har -o petstore.arazzo.yaml
hornet import har capture.har -o petstore.arazzo.yaml --openapi petstore.openapi.yaml --origin https://api.example.com
hornet record --target https://api.example.com -o petstore.arazzo.yaml
```

`hornet validate` は Arazzo 1.0.x / 1.1.x の文書を検査します。

- 必須項目、ID の重複、ステップの呼び出し先（operationId / operationPath / workflowId）
- `goto`・`retry`・`end` の飛び先、`dependsOn`、`components` への参照
- すべての実行時式（`$steps.login.outputs.token`、`{$inputs.id}` の埋め込みなど）と、それが指すステップ・出力・入力の存在
- フィールド名の打ち間違い（`x-` で始まらない未知のフィールド）

`hornet run` はワークフローの HTTP ステップを順に実行します。

- OpenAPI の operationId / operationPath を解決し、パラメーター・リクエストボディを実行時式で組み立てて送信
- successCriteria（simple / regex / jsonpath）を評価し、ステップとワークフローの outputs を計算
- successCriteria がないステップは、ステータスコードが OpenAPI の responses に宣言されていれば成功（Respect と同じ。宣言がなければ 2xx）
- 応答を OpenAPI の記述と照合し、宣言にない Content-Type や、スキーマに合わない JSON ならステップを失敗にします。successCriteria があっても照合します（`--no-schema-check` で止められます）
  - スキーマにないプロパティは許します（Respect の `--allow-additional-properties` と同じ）。`--no-additional-properties` を付けると、Respect の既定と同じく失敗にします。`properties` が空か、`additionalProperties` を書いたスキーマには影響しません。`allOf` や `oneOf` だけで組み立てたスキーマも調べるので、そこは Respect より厳しくなります
  - OpenAPI 3.0 の `nullable` と 3.1 のスキーマに対応し、`writeOnly` の必須項目は応答になくてもかまいません。`format` も検査します
  - 応答とスキーマの `$ref` は、同じ文書とローカルの別ファイルをたどります。たどれないときはステップが失敗します
  - メッセージには場所（`/items/0/id`）と理由だけを出し、応答の値は入れません。JSON 以外の本文と応答ヘッダーは照合しません
- 応答は 60 秒まで待ちます（`--timeout`。ステップの `timeout` が優先）
- リクエストボディは JSON、フォーム（`application/x-www-form-urlencoded`）、`multipart/form-data` で送れます。multipart はオブジェクトの項目ごとに 1 つのパートになり、ファイルの送信には対応していません
- Redocly Respect の `x-security`（apiKey・basic・bearer、トークンを渡す oauth2 / openIdConnect）と `x-operation` に対応
- OpenAPI の認証スキームと Path Item に書いた `$ref` は、同じ文書とローカルの別ファイルをたどります。URL の先にある別文書はたどりません
- ワークフローに `x-cookie-jar: true`（hornet の拡張）があると、応答の Cookie をリダイレクト先と後のステップへ引き継ぎます。呼び出したワークフローとも共有します。GET・HEAD 以外のリクエストには、ブラウザと同じく `Origin` と `Sec-Fetch-Site: same-origin` も付けます（Django や Rails の CSRF 対策が確認するため。ステップで指定したヘッダーが優先）。付けなければ Cookie は引き継ぎません（Respect と同じ）
- ヘッダーのパラメーターに `x-from-cookie: XSRF-TOKEN`（hornet の拡張）を付けると、送信時点の Cookie の値を URL デコードしてヘッダーに入れます（`value` は使いません）。`x-cookie-jar: true` が必要で、Cookie がなければステップは失敗します
- outputs の Selector は jsonpath と、属性を取り出す xpath（`//input[@name='csrf']/@value` の形。HTML にも使えます）に対応。xpath が何にも一致しなければステップは失敗します
- 終了コードは 0 = すべて成功、1 = 失敗あり、2 = ファイルやソースが使えない
- onSuccess / onFailure（goto・retry・end）と、workflowId を呼ぶステップ（ネストしたワークフロー）に対応
- すべてのリクエストに W3C の `traceparent` ヘッダーを付けます。ワークフローの 1 回の実行が 1 つのトレースになり、呼び出したワークフローのリクエストも同じトレースに入ります。失敗したステップにはトレース ID（`trace: …`）を、`--format json` ではすべてのステップに `traceId` と `spanId` を出すので、Jaeger などで検索できます（サービス側が OpenTelemetry などでトレースを記録している場合）
  - 一般的な設定では、このヘッダーの付いたリクエストをサービスが必ず記録します。`--no-traceparent` で付けないようにできます。ステップで指定した `traceparent` があれば、それをそのまま送ります
  - `hornet load` は、割合を指定したときだけ付けます（下の `--trace-sample-rate`）
- `--format junit` で JUnit XML を出力（ワークフローごとに testsuite、ステップごとに testcase）
- 失敗したステップには、条件の中の式が実際に何だったか（`$response.body#/total < 100 ($response.body#/total was 120)`）と、応答の本文の先頭（10 行まで）を出します
  - 名前から認証情報とわかる値と、リクエストで送った認証情報は伏せます。それ以外の値は伏せないので、個人情報を返す API では、ログを見られる範囲に気をつけてください
  - 実際の値は、JSON（`criteria` の `actual`）、JUnit、HTML、OpenTelemetry のスパンにも入ります。本文は、標準出力の形式が `text` のときだけ出します
- `--html FILE` で、結果を 1 つの HTML ファイルに書き出します。ワークフローごとに、各ステップの開始と長さ、判定、送ったリクエストと応答を並べ、失敗の原因になったステップは開いた状態で出します。スクリプトも外部ファイルも使わないので、CI の成果物としてそのまま開けます
  - 秘密の値は `--har` と同じ規則で伏せます。outputs も、秘密らしい名前の値は伏せます。秘密らしい名前のない個人データは残るので、渡す相手に注意してください
  - 20,000 文字を超える本文は途中までです（全体は `--har` にあります）
  - 失敗したステップには、同じリクエストを送り直す `curl` のコマンドを載せます。認証情報は `$MASKED_0001` のような環境変数になるので、自分の値を入れてから実行します
- 応答時間を、DNS の問い合わせ、TCP 接続、TLS ハンドシェイク、応答待ち、本文の受信に分けて出します。HTML では時間軸の色で、`--format json` ではステップの `timings`（`dns`・`tcp`・`tls`・`wait`・`receive`、ミリ秒）で、HAR では `timings` で見られます
  - 接続を使い回したリクエストには、DNS・TCP・TLS の値がありません。リダイレクトをたどったときは合計です
  - リクエストの送信にかかった時間は `wait` に入ります。プロキシを通すときは、プロキシへの接続が `tcp` に入ります
  - 途中で失敗したときも、そこまでの値を出します。タイムアウトがどの段階で起きたかがわかります
- `--trace-url 'http://localhost:16686/trace/{traceId}'` のように、トレースを見るツールのアドレスを渡すと、HTML のトレース ID がリンクになり、テキスト出力にもそのアドレスを出します。`{spanId}` も使えます
- `--otlp-endpoint http://localhost:4318` で、実行結果を OpenTelemetry のスパンとして OTLP/HTTP で送ります。ワークフロー、ステップの順に親子になり、リクエストを送ったステップの下には、サービス側が記録したスパンがつながります。OpenTelemetry Collector のほか、Jaeger など OTLP を直接受け取れるツールにも送れます
  - 指定しないときは、`OTEL_EXPORTER_OTLP_ENDPOINT` か `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` があればそこへ送ります。認証用のヘッダー（`OTEL_EXPORTER_OTLP_HEADERS`）、`OTEL_SERVICE_NAME`（既定は `hornet`）、`OTEL_RESOURCE_ATTRIBUTES` なども使えます。環境変数での送信は `OTEL_TRACES_EXPORTER=none` で止められます
  - 送れなかったときは警告を出すだけで、終了コードは変わりません
  - 形式は JSON です。gRPC には対応していません
- `--har FILE` で、送ったリクエストと応答を順に HAR 1.2 で書き出します（リトライ、ネストしたワークフロー、送信に失敗したリクエストを含む）。`Authorization`・Cookie・`x-security` の値と、秘密らしい名前のヘッダー・クエリ・ボディ項目の値は `masked-0001` のような値に置き換え、同じ値がほかの場所に現れたときも置き換えます。同じ値は同じ置き換えになるので、どの応答のトークンをどのリクエストが送ったかは追えます。秘密らしい名前のない個人データはそのまま残ります。リダイレクトは最終応答だけを記録し、`comment` に行き先を書きます
- `application/x-www-form-urlencoded` のオブジェクト payload はフォームエンコードして送信（配列は同じキーを繰り返す）

`hornet load` は同じワークフローで負荷をかけます。自分が管理するサーバーにだけ使ってください。

```bash
hornet load my-workflows.arazzo.yaml -w checkout --vus 50 --duration 30s
hornet load my-workflows.arazzo.yaml -w checkout --stage 1m:50 --stage 5m:50 --stage 30s:0
hornet load my-workflows.arazzo.yaml -w checkout --vus 200 --rate 100 --format json
hornet load my-workflows.arazzo.yaml -w checkout --rate 100 --threshold 'p95<500ms' --threshold 'errors<1%'
hornet load my-workflows.arazzo.yaml -w browse=9 -w checkout=1 --rate 100
hornet load my-workflows.arazzo.yaml -w checkout --stage 5m:200 --interval 10s
hornet load my-workflows.arazzo.yaml --mix-from traffic.har --rate 100
hornet load my-workflows.arazzo.yaml -w checkout --data users.csv --data-per vu --vus 50 --once login --think-time 1s-3s
hornet load my-workflows.arazzo.yaml -w checkout --stage 5m:200 --html load.html
hornet load my-workflows.arazzo.yaml -w checkout --rate 100 --trace-sample-rate 1% --trace-url 'http://localhost:16686/trace/{traceId}' --html load.html
hornet load my-workflows.arazzo.yaml -w sign-up --unique 'email=user-{}@example.com'
```

- `hornet run` と同じ処理でワークフローを繰り返し実行し、リクエスト数、失敗した反復の数、ステップごとの p50 / p95 / p99 を出します。失敗があるときは、成功した分だけの値（`passed only`）とステータスコードごとの件数も出します。`--threshold` が見るのは失敗も含む値です
- `--rate` は 1 秒に始めるワークフローの数です。空いている VU がなく始められなかった分（予定から 0.1 秒を超えて遅れた分）は dropped として数えます。`dropped` に条件がないときは 1% 未満が合格の条件になり、足りなければ `--vus` を増やすよう警告します
- 応答は 60 秒まで待ちます（`--timeout`。ステップの `timeout` が優先）。終了時刻を過ぎて 30 秒（`--grace`）たっても終わらない反復は打ち切り、失敗として数えます。打ち切った反復のリクエストは、件数と応答時間に入りません
- Ctrl-C か SIGTERM で止めると、そこまでの結果を出して終了コード 130 で終わります。実行中だった反復は数えません
- 応答の前に接続が切れた GET・HEAD・OPTIONS・TRACE は 1 回だけ送り直し（`hornet run` も同じ）、その件数を出します。POST などは二重に実行されるおそれがあるので送り直さず、失敗にします
- `--stage 時間:目標` を並べると、負荷を 0 から順に直線的に増減します。目標は VU 数（`30s:50`）か 1 秒あたりの開始数（`30s:200/s`）で、混ぜて使うことはできません。開始数のときの `--vus` は同時に動く上限です
- `-w` を複数並べると、`ID=重み` の比率で混ぜて実行します。入力（`-i`、`--data`、`--unique`）は共通です
- `--mix-from HAR` は、記録した通信に含まれる操作の数に最も近くなるように、各ワークフローの比率を決めます（`-w` で候補を絞れます）。決めた比率と、操作ごとの「記録での割合 → 計画した割合」を stderr に出します。OpenAPI にないリクエストは数えません。ワークフローのステップは 1 回ずつ実行するものとして数え、`goto` と `retry` は考えません。再現するのは比率だけで、記録した時刻や速さは再現しません
- 応答のスキーマは照合しません。`--schema-check` を付けると `hornet run` と同じ照合をしますが、JSON の本文をすべて読むので、大きな応答では出せる負荷が大きく下がります。`--no-additional-properties` も一緒に使えます
- `--data FILE` で、利用者ごとに違う入力を渡します。1 行目が入力名の CSV か、オブジェクトを並べた JSON 配列です。CSV の値は `-i` と同じ規則で読み、同じ名前の `-i` より優先します。行数が VU 数より少ないと警告します
  - `--data-per iteration`（既定）は反復ごとに次の行を使い、最後まで使うと先頭へ戻ります。`vu` は VU ごとに 1 行を使い続けます。`once` は各行を 1 回だけ使い、行がなくなると試験を終えます
- `--unique 'email=user-{}@example.com'` で、会員登録のように重複できない入力を作ります。`{}` は反復ごと、実行ごとに違う英数字になります。値は文字列です
- 接続は VU ごとに使い回し、Cookie は反復ごとに空にします
- `--once login` で、ログインなどのステップを VU ごとに初回だけ実行します（繰り返し可。`checkout/login` の形でも指定できます）。2 回目からはそのステップの outputs を使い、Cookie も空にせず引き継ぎます
  - 反復が失敗すると、その VU は次の反復でログインからやり直します。トークンの期限が切れても続けられます
  - `--data` と使うときは `--data-per vu` が必要です。`--unique` の値は初回だけのステップに渡したものも次の反復で変わるので、後のステップでは入力ではなく outputs を使ってください
  - `-w` で混ぜるときは、ワークフローごとにログインします。`--mix-from` の比率は、初回だけのステップも毎回実行するものとして決めます
- `--think-time 1s-3s` で、ステップの後に 1〜3 秒のばらついた待ち時間を入れます。`2s` なら一定です。`--think-time list:5s-10s` のように、ステップごとにも指定できます（繰り返し可）。待ち時間は応答時間に入りません
  - 待ち時間を入れると、VU 数が同時に使っている利用者の数に近くなります。入れなければ、各 VU は休まず送り続けます
  - VU 数で流すときは、次の反復までも待ちます。`--rate` では次の反復の開始時刻が決まっているので、反復の最後では待ちません
  - 終了時刻までに次のステップへ進めない反復は、そこでやめます。終わった反復にも失敗にも数えず、やめた数（`interruptedIterations`）を出します
- 結果を時間で区切った表も、実行しながら 1 行ずつ出します。`--stage` で負荷を上げると、どの VU 数や開始数から遅くなったかがわかります。区切りは 20 行以内になるきりのよい長さで、`--interval 10s` のように変えられます
  - 1 行には、その間に終わったリクエストを数えます。負荷（`VUs` か `target/s`）は指定した値の平均です。`started/s` が `target/s` を下回れば、VU が足りていません。応答時間の誤差は 1% ほどです
  - 最後の行には、終了時刻のあとに終わった分も入ります。打ち切った反復のリクエストも数えるので、合計が全体の件数より多くなることがあります
  - `--format json` では表を stderr に出し、結果の `timeline` にステップごとの値も入れます
- 応答時間の内訳（DNS の問い合わせ、TCP 接続、TLS ハンドシェイク、応答待ち、本文の受信）も集計します
  - 表示には全体の p95 と、接続を開いたリクエストの数が出ます。`--html` では推移とステップごとの値も見られます
  - `--format json` では、全体と各ステップの `phases` に段階ごとの p50・p95・p99 が、`timeline` の `meanPhases` に平均の内訳が入ります
  - DNS・TCP・TLS の値は、接続を開いたリクエストだけの集計です。`meanPhases` は全リクエストでならした値なので、足すと平均の応答時間とほぼ同じになります
- `--html FILE` で、結果を 1 つの HTML ファイルに書き出します。応答時間・負荷・リクエスト数・失敗の推移のグラフと、条件の合否、失敗の原因、ステップごとの表が入ります。標準出力の形式は変わりません
  - 失敗の原因ごとに、リクエストと応答の見本を 3 件まで載せます。`hornet run` と同じように、認証情報を伏せ、送り直す `curl` のコマンドを付けます。応答の本文は 64 KB までです
- 表示には、失敗の原因ごとに、条件の中の式の実際の値と、応答の本文の先頭を 1 件ずつ出します。JSON では値が `errorExamples` に入ります
- `--trace-sample-rate 1%` で、その割合の反復のリクエストに `traceparent` を付け、サービスにトレースを記録させます。反復 1 回が 1 つのトレースです。失敗の原因ごと（3 件まで）と、ステップごとの最も遅いリクエスト（3 件まで）のトレース ID を、結果と HTML に出します
  - 指定しなければ付けません。残りの反復にも付けないので、何を記録するかはサービス側の設定のままです
  - 選ばれなかった反復の失敗や遅いリクエストには、トレース ID がありません
  - `100%` で全リクエストに付けます。トレースが終わってから残すものを選ぶ方式（テールサンプリング）のサービスに向いています。入口で「1% だけ記録」のように選んでいるサービスでは、全件が記録されて本番より負荷が増えることがあります
  - `--trace-url` と `--otlp-endpoint` は `hornet run` と同じです。スパンを送るのは、付けた反復だけです。送信が追いつかない分は捨てて負荷を優先し、件数を警告します。`OTEL_*` の環境変数だけでは送りません
- `--threshold` で合格の条件を指定します（繰り返し可）。`p50`・`p95`・`p99`・`mean`・`max` は `500ms` や `2s`、`errors`（失敗した反復の割合）と `dropped` は `1%`、`rps`（1 秒あたりのリクエスト数）は数で書きます。`login:p95<200ms` や `checkout/login:errors<1%` のようにステップごとにも指定できます（`rps` と `dropped` を除く）
- 終了コードは 0 = すべての条件を満たした、1 = 満たさない条件がある、2 = ファイルや指定が使えない。全体の `errors` に条件がないときは、失敗した反復が 1 つでもあれば 1 です。130 = 途中で止めた

テストデータの準備と後片付けは、シェルスクリプトに書けます。`trap` に登録した後片付けは、条件を満たさなかったときも、Ctrl-C で止めたときも動き、終了コードは hornet のものが残ります。

```bash
#!/usr/bin/env bash
set -euo pipefail
trap ./cleanup.sh EXIT

./seed.sh > users.csv   # 1 行目は入力名
hornet load my-workflows.arazzo.yaml -w checkout --data users.csv --vus 50 --duration 5m
```

`hornet record` は手元に立つ記録用のリバースプロキシです。ブラウザ・アプリ・既存のテストの接続先をプロキシに向けると、通った通信からワークフローを作ります。

```bash
hornet record --target https://api.example.com -o flow.arazzo.yaml [--har flow.har] [--listen 127.0.0.1:4010] [--openapi FILE] [--workflow-id ID] [--keep-pages] [--force]
```

- Ctrl-C か SIGTERM で記録を止め、`-o` には `hornet import har` と同じ Arazzo と OpenAPI を、`--har` には秘密の値を伏せた HAR を書きます。どちらか一方は必須です。取り込みに失敗したときは、`--har` がなくても伏せた HAR を `flow.arazzo.recorded.har` に残します
- `--target` は origin だけです。パスはそのまま渡します
- 転送のとき書き換えるのは、`Host` と、プロキシを指す `Origin`・`Referer`、対象を指す `Location` と `Access-Control-Allow-Origin`、Cookie の `Domain`・`Secure`・`SameSite=None` だけです。本文は書き換えないので、応答の中の絶対 URL をたどった先は記録されません。圧縮と条件付きの取得は、本文を読めるように外して転送します
- 記録中の通信はメモリに持ちます。10 MB を超える本文は転送しますが記録しません。WebSocket は 501 を返します
- 複数の利用者やタブの通信は 1 本の流れとして並びます。1 つの操作ごとに記録してください

`hornet import har` は HAR キャプチャから実行できる Arazzo ワークフローと、必要な OpenAPI 3.1 文書（QUERY メソッドを含むときは 3.2）を作ります。

```bash
hornet import har capture.har -o petstore.arazzo.yaml [--openapi FILE] [--origin ORIGIN]... [--workflow-id ID] [--keep-pages] [--force]
```

- 出力は `OUT.arazzo.yaml` と、`--openapi` で説明できなかったリクエストの `<stem>.openapi.yaml`（複数 origin のときは origin ごとに 1 つ）。既存ファイルは `--force` がないと上書きしません。HAR と `--openapi` のファイルそのものには `--force` でも書き込みません。既定の生成名が `--openapi` のファイルと重なるときは `<stem>.captured.openapi.yaml` を使い、`-o` が入力ファイルを指すときは終了コード 2 で止まります
- 元の OpenAPI を渡すと、method + path テンプレート + server のベースパスで一致するリクエストはその operation を使い、生成文書には差分だけが入ります。すべて一致すれば生成文書は書きません。キャプチャした origin が文書の絶対 server と 1 つでも一致するときは、一致する origin のリクエストだけをその文書に照合します。どれも一致しないとき（ステージング環境のキャプチャなど）は照合を許しますが、`--base-url` を指定しない限り文書の server へ送られることを警告します
- 応答（途中のリダイレクトを含む）が設定した Cookie を後のリクエストが送っているときは、ワークフローに `x-cookie-jar: true` を付け、その Cookie はステップに書きません。応答が設定していない Cookie は入力にします
- HTML ページは、後のリクエストが使う Cookie や CSRF トークンなどを最初に渡しているときだけステップとして残します。画面の表示も負荷試験などで再現したいときは、`--keep-pages` で GET の HTML ページをすべて残します（画像やスクリプトは残しません）。トークンは xpath の Selector（`//input[@name='_csrf']/@value` など）で取り出し、`$steps.<step>.outputs.<name>` で渡します
- 同じリクエストの Cookie と同じ値（URL デコード後）のヘッダーは、Angular・axios・Laravel などの CSRF 対策とみなして `x-from-cookie` で渡します。Cookie を除いた HAR では値を比べられないので、慣例の名前（`X-XSRF-TOKEN` は `XSRF-TOKEN` Cookie、Django の `X-CSRFToken` は `csrftoken` Cookie）だけを Cookie から取るものとし、最初のページもステップとして残します
- 静的ファイル（上の条件に当たらない HTML を含む）と拡張子によるスキップは GET / HEAD にだけ適用し、拡張子の判定は応答に MIME タイプがないときだけ使います。CORS プリフライト、WebSocket、応答のないエントリ、GET で受け取るイベントストリーム（`text/event-stream`。画面を閉じるまで終わらないため）も飛ばします。リダイレクトは開始時刻順で直後に続く Location のエントリと、リダイレクトが示すメソッド（303 と POST の 301/302 は GET など）が一致するときだけまとめて最終応答にします。条件付きリクエストのヘッダー（`If-Match` 以外の `If-*`）、`traceparent` などのトレース用ヘッダー、`Accept: */*` は落とし、304 の応答は「本文不明の 200」を期待するステップにします。使える開始時刻がないエントリはファイル内の順序を保ったまま末尾に回します
- 前の応答にあった値が後のリクエストのパス・クエリ・ヘッダー（`Authorization` の `<scheme> <credential>`。`Basic` 以外は scheme の文字列を残す）・Cookie・JSON ボディ・フォームに現れると、`$steps.<step>.outputs.<name>` の参照にします。JSON の文字列フィールドには `{$steps...}` の埋め込み式を使って文字列のまま渡します。名前が一致しなくても、UUID・6 桁以上の数値・トークン・英数字混在の ID・メールアドレスのような識別子らしい値はつなぎます。情報の少ない値は名前と文脈が一致するだけでは足りず、名前の末尾が `id`・`uuid`・`key`・`code`・`slug`・`ref`・`cursor`・`number`・`no` などの識別子を表す場合に限ってつなぎます。そのため数量・フラグ・状態・地域・`page`・`limit` は同じ名前でもリテラルのままです。`id` は囲んでいるオブジェクト／配列のキー（`data`・`items`・`results` のような入れ物の名前は飛ばします。JSON:API では `type`）、なければ生成側リクエストのパスの最後のパラメーター以外のセグメント（単数形）を文脈として持ちます。リソースを指す値は、そのリソースの別の識別子ともつなぎます（`/issues/42` と `number`、`build: 318` と `build.number`、`/articles/hello-world` と `slug`）。ID を `entry_ids: [5, 8]` のようにまとめて送る値もつなぎます。パスに `/booking` があれば `bookingid` も ID とみなします。同じ値の `number` と `id` があるとき、URL には `number` を使います。`version` は読み取ったのと同じパスへ送り返すときだけつなぎます。長い数値は、生成側の名前が識別子を表すか名前が一致するときだけつなぎます（金額や件数の偶然の一致を避けるため）。この規則により、`GET /pets/1` の `1` が `GET /me` の `id` につながることはなく、普通のパス単語はパラメーター化されません（既知の秘密値と一致・包含するセグメントを除く）。クライアントが先に送った値のエコーはつなぎません
- Authorization、Cookie、session / passphrase / private key / access key / OTP / JWT を含む秘密らしい名前のヘッダー・クエリ・ボディ項目は `$inputs.<name>` にし、ワークフローの `inputs` に必須として並べます。パスワードと同じフォームやオブジェクトで送ったログイン名（`username`・`email` など）も、別の利用者で実行できるように入力にします。入力の型はキャプチャした JSON の型（文字列、整数など）を使います。キャプチャした秘密の値は出力ファイルにも要約にも書きません。同じ値は同じ入力を使います。`text/plain` などのテキストボディでも JSON のオブジェクト／配列として解釈できるものは JSON として扱い、コンテンツタイプはキャプチャしたまま残します。それ以外のテキストボディや、構造化テキストを含む JSON の文字列値が秘密らしいキーを含むときは、その値全体を入力にして警告を出します
- stderr にステップ数、飛ばした理由、推定した依存（`consumer <- expression`）、必要な入力と `hornet run` のコマンド、警告を出します。終了コードは 0 = 成功、2 = 読めない・壊れた HAR、出力から既知の秘密値を安全に除去できない、取り込めるものが残らない、既存ファイルがある、`-o` が入力ファイルを指す場合

Redocly Respect での実行（2.99.0 で確認）:

- トークンを JSON の応答で受け取り、ヘッダーで送る API から作ったファイルは、Respect でもそのまま動きます
- 画面でのログインや Cookie のセッションを含むファイルは hornet でだけ動きます。Respect は xpath の Selector に対応せず、ステップ間で Cookie を引き継がないためです。取り込み時に警告を出します

取り込んだファイルを書き込みのある環境で実行する前に、固定値のまま残った ID がないか確かめてください。残っていると、別のデータを書き換えても成功と表示されることがあります。

推定の精度は、正解を付けた [conformance/accuracy/](conformance/accuracy/) の通信例で CI が測り、適合率 98%・再現率 92% を下回ると失敗します。通信例は自作なので、実際の API での精度を保証する数字ではありません。ルールを合わせる前の実在のアプリ 4 つ（Miniflux、PocketBase、Directus、Memos）では、適合率 100%（103/103）・再現率 95%（103/108。下の「名前が URL の 2 区切りにまたがる値」を除く）でした。

既知の限界:

- 名前も文脈も手がかりにならない小さな数値や単語はつなぎません（一覧で選んだ担当者の `id: 4` を `assigneeId: 4` で送る、予約の `total` を支払いの `amount` で送る、など）。リテラルのまま残るので、手で `$steps...` に直してください
- 名前が URL の 2 区切りにまたがる値（`name: "memos/abc"` と `/memos/abc`）はつなげません。実行時式では文字列を分けられないためです
- 所有者と名前で指すリポジトリ（`/repos/alice/widgets`）は、一覧から選んだときも固定値のままにします。一覧の何番目かは、リポジトリが増えると変わるためです
- Cookie を除いて書き出した HAR では、どの Cookie が必要だったかを判断できません。画面から値を受け取る流れがあれば `x-cookie-jar: true` を付け、警告を出します
- 画面の値として取り出すのは `<input type="hidden">` と `<meta>` だけです。スクリプト内に埋め込まれた値は入力になります
- ファイルを含む multipart とバイナリのリクエストボディ、および未対応の Content-Type のボディは、理由（未対応の場合は Content-Type 名も含む）を警告して省略します
- 同じ名前のクエリパラメーターはマップで表せないため、`in: querystring` のパラメーター 1 つにまとめます。このパラメーターに実行時に差し込まれる値はパーセントエンコードされません
- 作る OpenAPI のスキーマは、記録した応答だけから推定します。記録では常に文字列だった項目が後で null になると、`hornet run` のスキーマ検査で失敗します（`--no-additional-properties` なら、記録になかった項目が増えたときも）。OpenAPI を直すか `--no-schema-check` を付けてください
- メールアドレスやユーザー名のような個人データは秘密として扱われず、パスワードと一緒に送ったログイン名のほかは、リテラルのまま残ります

検査項目ごとのテストケースは [conformance/](conformance/) にあります。

## GitHub Actions で使う

リポジトリのルートが composite action になっているので、別のリポジトリから
`uses: hornet-test/hornet2@v0.5.0` で `hornet run` を実行できます。

```yaml
- uses: actions/checkout@v4
- uses: hornet-test/hornet2@v0.5.0
  with:
    file: workflows/petstore.arazzo.yaml
    workflows: |
      get-pet
    inputs: |
      id=1
      tags=["a", "b"]
    base-url: http://localhost:8080
    junit: report.xml
```

初回はアクションのチェックアウトから `cargo install --locked` で hornet を
ソースからビルドします（Linux / macOS 対応）。ビルドしたバイナリは
`actions/cache` に保存され、OS・アーキテクチャ・ビルドに影響するソースの
ハッシュが変わらない限り再利用されます。

| 入力 | 必須 | 内容 |
| --- | --- | --- |
| `file` | はい | 実行する Arazzo ファイル |
| `workflows` | | 実行する workflowId。1 行に 1 つ。省略すると全ワークフロー |
| `inputs` | | ワークフロー入力。1 行に 1 つ `name=value`（値に空白や `=` を含められます） |
| `base-url` | | すべてのリクエストの送り先 URL |
| `junit` | | JUnit XML の出力先 |
| `html` | | HTML レポートの出力先 |

CLI でも `hornet run my-workflows.arazzo.yaml --junit report.xml` のように
`--junit` を指定すると、標準出力の形式（テキスト、`--format json`、
`--format junit`）はそのままに、指定したファイルへ JUnit XML を書き出します。
ワークフローが失敗してもファイルは書き出され、終了コードは 0 / 1 のままです。
ファイルを書けないときはエラーを stderr に出して終了コード 2 で終わります。
1 回の実行でログとレポートの両方が得られます。

## 開発

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

[MPL-2.0](LICENSE)
