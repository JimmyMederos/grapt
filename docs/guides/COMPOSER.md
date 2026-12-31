# Composer

In R, type `@` followed by part of a file name to search the attached Session's
workspace. Use Up/Down to choose a result and Enter or Tab to insert its relative
path. Paths with spaces are quoted. Then continue your message and press Enter
to send it. The agent opens referenced files with its normal tools and permission
prompts.

Escape closes the picker and keeps your draft. It stays closed until the query
changes. Email addresses do not open the picker. Searches follow workspace ignore
rules and omit `.git` metadata and child symlinks. A “Search limited” message means
that narrowing the query can reveal more matches: each search scans at most
10,000 entries to depth 32 and keeps 64 results. The composer accepts up to 64 KiB.

## Assistant questions

The assistant asks with `request_user_input` and keeps working. A row above the
composer says how many questions are waiting; it takes neither the keys nor the
running turn. Click it or press F6 to open them in the input band, one at a time.
**Later** or Escape puts them back behind the row with your answers so far.

Click an option, or use Up/Down and press Enter to choose it.
A question that takes one answer then shows the next. For a question that allows
several, a click or Space toggles each option, and Enter goes on. **Other** opens
a line for your own answer; press Enter to keep it.

**Back** and **Next**, or Shift+Tab and Tab, move between questions and keep every
answer. **Submit**, or Enter on the last question, sends all answers and
**Decline** declines them. While you type your own answer, Escape returns to the
options. What you send reaches the assistant at the next step of its turn, or
starts one new turn if it is idle. A question stays open after its turn ends,
when you disconnect and across a service restart. The assistant can withdraw it,
and stopping the Session or rewinding past the question does too; an answer sent
after that is refused.

A helper agent, a session that is not saved and a script that calls the tool wait
for the answer instead. Such a question opens at once, Escape declines it, and
it ends with its call. Headless and `run` sessions without
a person return `no_user_available` immediately so the assistant can continue
with an assumption or explain what is blocked.
