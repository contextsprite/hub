# Show without reading: the model writes a query, the box answers

Status: the owner decided on 2026-12-24 to build this as a two-week trial. Step 1 is built: `show` and `shape` in chat (`crates/sprited/src/show.rs`, wired in `talk` in `mcp.rs`), with the proof over the whole exchange in `crates/sprited/tests/show.rs`. Step 2 adds per-source privacy questions in chat. Masking and the local model are not part of this.

## What is built

- `show { title, rows, totals, caption }` is offered in chat only, beside `query`. It runs through the same engine with the same limits. `totals` must return exactly one row. The card shows the first 50 rows and says how many are left out. The model is told `shown`, `nothing matched`, or what is wrong with the query. What is wrong is told only for a query that could not be read (a wrong column name); one that fails while it runs over the rows gets one fixed sentence, because SQLite's own words can quote a row then. A time written with its own offset is moved to the person's clock.
- `shape` gives the model what it writes the query from: types, their `about` line, column names and kinds, no counts and no source names. Value lists are given only for text columns named `category`, `status`, `list`, `kind` or `state` (this fixed list is what "marked as a kind" means for now) that have at most 30 distinct values of at most 24 characters each. `schema` is unchanged and still has counts.
- At most three `show` calls per question; a failed one counts; a fourth is refused without being run.
- The card is the one the app already draws. It carries one new field, `asked`: the model's own call. In later turns the model is recalled that call and not the card's lines.
- The box keeps no locale, so numbers are written whole or with two decimals and without a thousands mark, and days as `4 Nov` (with the year when it is not this one, and the time when the value has one).
- Counts for the trial are kept per person in the table `show_trial` (day, how `show` ended: `shown`, `nothing`, `error` or `none`; whether `query`, `search` or `get` was used afterwards; number of questions) and read at `GET /v1/model/show-trial?days=14`. A question counts once, by its last `show`. No row content is in them. "Shown wrongly" is the owner's to mark and is not counted here.
- The owner's answers to the open questions: short value lists may be sent; "nothing matched" stays.

## Today

In chat (`talk` in `crates/sprited/src/mcp.rs`) the model calls `schema`, `search`, `get` and `query`. Each tool result goes back to the model as text, up to 20,000 characters. To answer "what did I pay the energy company in November?" the model runs `query`, reads the rows, and then writes them out again in words or in a `card_show` card. Every row passes through the model twice.

## The idea

Add one tool, `show`, beside `query`. The model gives a query and a caption; the box runs the query and the app draws the result. The rows go to the phone, not to the model.

```
show {
  title:   "Energy, November",
  rows:    "SELECT at, title, amount FROM \"transaction\" WHERE ... ORDER BY at",
  totals:  "SELECT round(-sum(amount),2) AS paid, count(*) AS n FROM \"transaction\" WHERE ...",
  caption: "You paid {paid} in {n} payments."
}
```

The model gets back one of three words: `shown`, `nothing matched`, or an error in the query (a wrong column name, say, which contains no data). Nothing else.

## What the model is given, and what leaks

| Given | Why | What it tells the model's provider |
|---|---|---|
| The question | It has to be understood | That the person has an energy company and cares about November. Unavoidable. |
| Types, their `about` line, column names and kinds (`schema` as it is, without `count`) | To write the query | What sorts of things the person keeps: that there is a `transaction` table with a `category`. Not what is in it. |
| Value lists for columns with few distinct values (proposed: text columns with at most 30 values, each at most 24 characters, and only where the column is marked as a kind, such as `category`, `status`, `list`) | To match "the energy company" to `category = 'energy'` | The set of categories in use. Not which rows have them. |
| The three outcome words | To know whether to try again | One bit per query: something matched or nothing did. |

Not given: titles, counterparties, amounts, dates of rows, ids, counts, totals. `count` is dropped from the shape because it is a fact about the rows.

The one-bit leak is real: a model could ask twenty yes/no queries and learn a value. The bound is the turn limit already there (24 turns in chat); the proposal is at most 3 `show` calls per question, and a failed one counts.

Merchant names are the hard case. They are many, long and personal, so they are not sent. The model matches by category where there is one, or writes `title LIKE '%energy%'` blind. When that finds nothing, the fallback below applies.

## The query form

Reuse `query`'s language and its engine (`Store::ask_sql`) unchanged. It already gives what is needed: one SELECT, refused by SQLite's authorizer if it touches anything other than the types the session may read, read-only, stopped after 3 seconds, at most 200 rows. A narrower language would need its own parser and the model writes SQL well. `show` adds two rules on top: `totals` must return exactly one row, and `rows` is cut to 50 for display with "and N more" under it.

## How the result is shown

The app draws what it draws for `card_show` today (`ChatCard`: title, headline, sections of rows with lead, title, detail and figure), filled by the box instead of the model:

- the caption becomes the headline, each `{name}` replaced by that column of the `totals` row;
- the first date column is the lead, the first text column the title, the last number the figure; other columns go to the detail line;
- numbers and dates are formatted by the box for the person's locale. The model cannot, since it does not see them.

An unknown placeholder is shown as a dash and the card still appears. The model's own reply beside the card is one line written before it knows the answer ("Here is what went to energy in November."), so it must not state a figure.

## When this path is used

The model decides, by which tool it picks. The system prompt says: use `show` when the person wants to see something that a query answers; use `query` when you must reason about the rows yourself.

Privacy defaults off. A signed device reads `privacy` on each source and sets it with POST `/v1/sources/{id}` and `{"privacy":true}`. Chat asks before returning private `query`, `search` or `get` results. SQL includes all sources contributing to any referenced item type, even if a filter might exclude one. The count covers returned rows, including aggregate rows. The person sees, in the chat:

> To answer this I need to read the rows themselves: about 14 payments from November and December. They would be sent to Claude. **Send them** · **Just show me**

"About 14" is computed by the box. One yes covers that question, not the conversation. With privacy mode off, chat behaves as today and `show` is simply a faster and cheaper way to answer lookups.

## Follow-up questions

The model's own `show` call stays in the conversation, as tool calls do now. For "and in December?" it sees its earlier query and caption and changes the dates. It needs the query, not the result. "And the one before that?" or "the biggest of those" also work: they are edits to the query (`ORDER BY amount LIMIT 1`). What does not work is anything that refers to a value on screen that the model never saw ("what is that Northwind one?"): the model can only filter on the word the person typed, which then is part of the question.

## Two examples

**One that works.** "What did I pay the energy company in November?" The model has the shape: `transaction(id, title, at, amount, counterparty, category)`, category one of energy, groceries, income. It calls `show` with the query above filtered on `category = 'energy'` and November. The box finds two rows, fills the caption: "You paid 175.75 in 2 payments.", and draws both payments. The model gets `shown` and says one line. "And in December?": the model sends the same plan with December's dates; the box shows one payment of 102.75. The provider saw the question, the column names and three category words. This is the test.

**One that falls back.** "Why is energy higher in December than November?" The model calls `show` with a per-month total, which is the right first step, and the person sees the two totals. But "why" needs the rows read: was there a second payment, a yearly settlement, a price change in the title? The model calls `query`; privacy mode stops it and the person gets the wording above. On **Send them** the rows go to the model and it explains. On **Just show me** the person gets the two months' rows side by side and no explanation.

## What this does not cover

Mail text, documents and files (the answer is in prose, which a query cannot summarise), browser tasks (the page is the data), workflow steps and morning rounds (no person is there to look at a card), and anything asking why, whether, or what to do. Those keep reading as today, or ask first under privacy mode.

## With masking and with a local model

Masking (board card "Masking experiment, step 1") replaces identifiers in text that does go to the model. The two fit together as layers: `show` for questions that need no rows, masking for the ones that fall back. Masking should also be applied to the value lists, and to words in the question that match a known counterparty; then the query comes back with the mask in it and the box puts the real value in before running it.

A local model on the desktop removes the leak altogether but is weaker. `show` suits it well: writing one SELECT from a schema is an easier job than reading 200 rows and summing them right, and the box does the arithmetic. A reasonable split is the local model for `show`, the cloud model only after a yes.

## How to measure

From the masking experiment's lookup count, three figures decide this:

1. The share of chat questions that are lookups (answered today with `query`, `search` or `get` followed by a card or a list). Under about a third, this is not worth a new path.
2. Of those, the share whose query needs no value the model does not have (it filters on dates, categories and words from the question). This is the share `show` can answer; the rest fall back.
3. Of those, how often the first query is right. Today the model can see an empty result and fix it; here it gets one word.

A fair trial: two weeks with the owner, privacy mode on, `show` offered. Count for each question whether it was shown, fell back with a yes, fell back with a no, or was shown wrongly (the owner marks these). Worth building if at least half of lookups are shown rightly first time and wrong answers stay under one in ten. A wrong card is worse here than in chat today, because the model cannot notice it.

## Open questions for the owner

- Is the category list an acceptable leak, or should value lists be off until masking is in?
- Should privacy mode be per conversation, per source, or a setting for the whole box?
- Is "nothing matched" worth its one bit? Without it the model cannot retry a blind `LIKE`.

## Step 2 protocol and unattended reads

On a thinking chat message with `privacy: {id,text}`, display the question and two buttons. POST to `/v1/chat/privacy/{seq}` signed with `{"id":"…","send":true}` for **Send them**, false for **Just show me**. Refresh chat on success or 409 (already closed). Consent applies only to the held result. Further reads ask again. The local card uses the existing sections and rows and recalls only the tool input. Signed GET `/v1/model/privacy-trial?days=14` returns asked, send and show counts.

While any source is private, rounds pause before collecting titles and workflow model steps fail closed because their prompts can already contain combined data. Local workflow steps continue. The chat graph lookup is disabled for the same reason. Direct agent grants are unchanged.
