# Measuring model requests

Recording defaults to off for each person. Set `SPRITE_MEASURE_REQUESTS=1`
on the box to allow recording. Each person must also send an authenticated
`PUT /v1/model/recording` with the JSON boolean `true` to opt in. An unset
preference or `false` keeps recording off for that person, even if another
household member opts in. Without the box switch, nobody is recorded.

Authenticated `GET /v1/model/recording` returns the effective boolean.
Switching off stops new
measurements. It leaves existing records and the separate access log intact.

`GET /v1/model/measurements?days=7` groups measured requests by task and
step for UTC calendar days including today. Only the latest 5000 calls
per person survive. Repeated history counts each time it is sent.
Compare `with_hits` with `requests` and inspect `hits[kind][class]`.
These are detector estimates. Checking samples with and without hits helps
find false positives and missed identifiers.

Use IDs from `GET /v1/model/calls` with `GET /v1/model/calls/{id}`.
The optional `request` contains sensitive provider JSON text (up to 256 KiB),
image count, truncation flag, full counts and hits marked by half-open UTF-8
byte offsets into the retained text. Image blocks are removed. A photo
retry keeps the final request. Nothing sent to the provider is masked.

The final call of each completed chat answer carries lookup figures.
Divide `lookups` by `answers` for the estimated lookup share. A lookup needs
successful calls to known read tools only, at least one result row, and
at least 60% of answer characters in case-insensitive words from results.
Spaces and punctuation count toward answer length. The summary totals
tool calls, rows, copied characters and answer characters across runs.
Word overlap can include coincidences and miss paraphrases. Unknown tools
are conservatively excluded from lookup classification.
