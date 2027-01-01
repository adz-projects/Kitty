# Plan: Google in Kitty, on Google's own MCP servers

Status: accepted 2026-12-31. Phase 0 ran on 2027-01-01 and passed; whether the sign-in outlasts eight days is checked from 2027-01-09. All five phases are built (see [phases 1 and 2](#as-built-phases-1-and-2) and [phases 3 to 5](#as-built-phases-3-to-5)). They have run against a stand-in for Google, not yet against a real account; [what is left](#still-to-check-with-a-real-account) needs one, and a phone. It replaces the earlier "Google MCP Aggregator" draft.

Kitty talks to Google's official MCP servers for **Gmail, Drive, Calendar, Tasks and Contacts**, for one or more Google accounts. The model does not see Google's tools. It sees about a dozen of Kitty's own, which call Google's.

Six phases, each useful alone. **Stop after each phase and report.** Phase 0 is a trial with a real account, and the rest waits for its result.

| Phase | What ships | Touches |
|---|---|---|
| 0 | A trial: one account, one search, one email sent through Google's approval form | a new `plugins/kitty-google` crate, example program only |
| 1 | Sign-in and Settings → Google, with no tools yet | engine, Kitty core, frontend |
| 2 | Search and read, with limits per provider and the web safeguard | engine, kitty-google, provider form |
| 3 | Private writes: drafts, labels, files, your own events, tasks | engine, kitty-google, approval card |
| 4 | Send, invite, share and trash | engine, approval card |
| 5 | More accounts, then Android | Kitty core, Android project |

## Why Kitty's own tools in front of Google's

Checked on 2026-12-31 by asking the five servers for their tool lists, which they give without a sign-in.

- They offer 72 tools: Gmail 30, Drive 18, Tasks 12, Calendar 9, Contacts 3. Names, descriptions and inputs alone are about 185,000 characters, roughly 46,000 tokens, on every request.
- Each service has its own search language, and each account would need its own copy of every tool.
- Adding them as ordinary MCP servers would give one On / Ask / Off for all of Gmail, reading and sending alike.

Google's servers still do what they are good at: they know who is outside your organization, what is shared, and what an administrator forbids, and they ask before risky actions.

## What the servers require

| Fact | Consequence |
|---|---|
| They speak MCP version 2026-07-28, which has no sessions. Each call is one HTTP request with its own token. | No connection per account. One small client serves every account and service. |
| To ask the user something, a server answers `resultType: "input_required"` with a form and a `requestState`. The client asks, then sends the same call again with the answer. | Nothing is held open while the user thinks: no paused timeouts, and no matching a form to a chat. |
| The engine's MCP library (rmcp 0.9) knows neither. | Google calls use their own client in `kitty-google`. The engine's library stays as it is, so other servers are unaffected. |
| Every request needs an `Mcp-Method` header, and a tool call `Mcp-Name` too. Google's guide does not list them; without `Mcp-Method`, four of the five servers answered "Header mismatch". | Send both, along with the headers and `_meta` fields the guide gives. |
| `tools/list` works with no sign-in. | It proves nothing about an account. "Connected" means a real call succeeded. |
| Contacts is read-only. Permanent deletion is blocked for apps like Kitty. | No contact editing, and "delete" means trash. |

## Rules for every phase

1. **Google is never an ordinary bundled tool.** In-process tools count as `Origin::Bundled` (`MCPManager::origin_of`), which has no limits by default. Every Google call is judged in `agent/access.rs`, and one that matches no rule is refused.
2. **Missing means Off.** A provider with no setting for a service, or none for an account, may not use it. The same goes for a session with no policy at all.
3. **Kitty never sends Google an "always allow".** Google saves those for the whole app, for 90 days, so an answer given to one provider's model would cover all of them. Kitty sends `ALLOW_ONCE` or `DENY_ONCE` and keeps lasting answers itself.
4. **The user's answer never passes through the model**, and the tokens are nowhere the model can read. The engine's data folder is already protected from the shell.
5. Tokens and client secrets never reach JS, `config.json` or a log line.
6. Nothing Google returns is learned by either memory engine.
7. Tool descriptions use the three lines `Use for:`, `Not for:` and `How:`.
8. Google belongs to the app `kitty`. Another app on the shared engine sees no accounts, tools or tokens.

---

## Phase 0: the trial

An example program in `plugins/kitty-google`, run by hand, with the user signing in through the browser. It starts from Google's [personal setup page](https://developers.google.com/workspace/guides/configure-mcp-servers#quick-setup). The crate's client (`client.rs`: one POST, JSON or SSE reply, `input_required`) is kept; the example is not shipped.

It must answer:

1. **Which client type works?** Google's documents disagree. The setup guide for agents says it must be a Web application client. The main guide also lists Desktop. Try Desktop first, because it accepts any local port.
2. Does sign-in return a refresh token, and does it still work after eight days? Personal mode should not have the seven-day limit. Sign in on day one so this is known before Phase 5.
3. Does a send to an outside address return a form, and does repeating the call with `ALLOW_ONCE` send exactly one email? Does `DENY_ONCE` send none?
4. Does a send to yourself go through with no form, as documented? Do trashing a message and deleting an event and a task each return one?
5. What happens when the user unticks a permission during sign-in?
6. How long do a search and a read take on each service, and how large are the replies?

To run it, from `plugins/kitty-google`:

| Command | What it does |
|---|---|
| `cargo run --example trial` | The whole trial, with a Desktop client |
| `cargo run --example trial -- web` | The same with a Web application client, if Desktop fails |
| `cargo run --example trial -- again` | After eight days: does the sign-in still work? |
| `cargo run --example trial -- forget` | Ends the access at Google and forgets the sign-in |

The sign-in is kept in the Windows Credential Manager under `kitty-google-trial`. The results go to `target/trial-results.json`, with no addresses and nothing that was read.

Known before the run, from Google's servers without a sign-in:

- A missing or expired sign-in is HTTP 401 with a failed tool result in the body, not a JSON-RPC error. An unknown tool name is an ordinary failed result, whatever the sign-in.
- Each tool lists the permissions it accepts at `/.well-known/oauth-protected-resource/<tool>`. One permission per service covers everything the trial calls: `gmail.modify`, `drive.readonly`, `calendar.events`, `tasks` and `contacts.readonly`.
- `send_message` also accepts `gmail.send.self`. Phase 4 could offer "email myself only".

### Results (2027-01-01, one personal account)

1. **A Desktop client works**, for signing in and for all five services. The Web application fallback was not needed or tried.
2. **Sign-in returns a refresh token, and it works.** The eight-day check is open until 2027-01-09.
3. **The form works.** An outside send raised one. `DENY_ONCE` sent nothing, and `ALLOW_ONCE` sent exactly one email.
4. **As documented.** An email to yourself, a new event and a new task ran with no form. Trashing the email and deleting the event and the task each raised one.
5. **Not answered.** Every permission was granted, so no call ran without one. Phase 1's sign-in tests must cover it.
6. **Fast, but large.** Reads took 0.1 to 1.1 seconds. Writes took 0.3 to 1.4, waiting for the user aside.

| Call | Results asked for | Reply |
|---|---|---|
| Search files | 5 | 40 KB |
| Recent files | 5 | 31 KB |
| Search events | 5 | 26 KB |
| Search mail | 5 | 13 KB |
| Read one email thread | | 5 KB |

What this changes in later phases:

- **Refusals carry no reason code**, though Google's guide says they do. The client marks a call as denied because it sent the "no". An administrator's block may lack its code too, so show Google's sentence as it is.
- **Trim search replies** (Phase 2). Five files cost about 10,000 tokens as Google sends them. Ask for no content snippets, and pass on only the title, type, date and ref.
- **Files that aren't text** (Phase 2): `read_file_content` refuses them and names `download_file_content`. `google_read` needs that second route, through `kitty-doc`.
- **Form text needs cleaning** (Phase 4). It is Markdown with HTML entities, and addresses come with invisible characters and a full-width "@" so they don't turn into links. Decode it for the card, and never compare an address with one taken from it.
- **Trash forms offer only "once" and "don't allow".** The "always" choices appear on sends, and Kitty leaves them out.

**Go on if** 1 to 3 work on a personal account. **Stop and report if** they don't. Calling Google's ordinary APIs is the fallback, but it loses Google's approval forms, so it would be a different plan.

## Phase 1: accounts and sign-in

### Client IDs
- **One per account, not one shared.** A Personal mode project needs no app review, shows no "unverified app" screen and has no seven-day limit, but works only for the account that created it.
- A client from an ordinary project can be used for several accounts, so an account may point to another's. The form suggests Personal mode.
- A work account may be blocked by its administrator. Show Google's reason, not a generic failure.

### Permissions asked for
- Kitty asks only for the services switched on, and for each account either **Read only** (the default) or **Read and write**.
- Google does not support adding permissions step by step for desktop apps. Any change signs in again with the full list, and the card says so before the browser opens.
- Compare what was granted with what was asked. A service whose permission was unticked shows "Needs permission", and the rest work.

| Service | Read | Write adds |
|---|---|---|
| Gmail | `gmail.readonly` | `gmail.compose`, `gmail.modify` |
| Drive | `drive.readonly` | `drive.file` |
| Calendar | `calendar.calendarlist.readonly`, `calendar.events.readonly`, `calendar.events.freebusy` | `calendar.events` |
| Tasks | `tasks.readonly` | `tasks` |
| Contacts | `contacts.readonly`; `directory.readonly` for a work account | none |

`drive.file` covers only files Kitty made. Renaming, moving, sharing or trashing any other file needs the full `drive` permission. That is a separate box, off by default: "Let Kitty change files it didn't make".

### Where secrets live
- The engine holds the client secret and refresh token, sealed as provider keys are (`crypto::encrypt`), in a new table `google_accounts` (migration 049) keyed by app and account. It has to: scheduled tasks run with Kitty closed.
- Kitty passes them on once and keeps no copy. `config.json` holds no account details, only permission levels.
- The engine refreshes a token under a lock per account, so calls made at once cause one refresh.
- A refused refresh marks that account "Reconnect" and leaves the others alone.

### Routes and flow
- `GET`, `PUT` and `DELETE /api/google/accounts/{id}`, app-scoped. Reads never return a secret. Delete revokes the token at Google, then removes the row. If Google can't be reached, the row still goes, and the card says how to revoke it by hand.
- Sign-in is in Kitty's Rust core: PKCE and `state`, a listener on this computer only, the system browser, `access_type=offline` and `prompt=consent`. It gives up after five minutes and can be cancelled.

### Settings → Google
- **On/off switch.** Off: no tools offered, no calls made.
- **Add account**, in three steps: open Google's setup page (and copy the return address, if Phase 0 finds it is needed); choose the file Google downloads; sign in. Rust reads the file, so the secret never enters the page. Then offer to delete the file, since it holds the secret.
- **Each account**: name, email, status, its services, Read only or Read and write, Reconnect, Disconnect.
- A short note: mail and documents can contain hidden instructions, and what Kitty does about it. Google requires apps either to screen for this or to document their own approach.

**Check:** connect, refresh, disconnect and reconnect; an unticked permission; two sign-ins at once; no secret in `config.json`, the logs, any reply or JS.

## Phase 2: search and read

### Tools
| Tool | Does |
|---|---|
| `google_search(query, sources?, accounts?, after?, before?, all_mail?, newest_first?)` | Searches the allowed services and accounts at once |
| `google_read(ref)` | One email thread, file, event or task in full. `ref` may also be a Drive file's web address, tried in each account the model may use |
| `google_agenda(from, to, accounts?)` | Events and dated tasks in order. "What's on tomorrow?" is not a search. |

- A result carries a `ref` naming its account, service and item. The model passes it back unchanged, so it cannot mix up accounts. Every use of a `ref` is checked against the provider's limits again.
- Search returns at most 5 items per service and account, each with title, people, date, a short extract and a link.
- Each service gets 10 seconds. One that fails, or wants an approval, is named in the reply and the rest are returned.
- Kitty builds each service's query in code: Gmail's operators, Drive's `fullText contains`, Calendar's own search on the main calendar. When only mail is searched, the model may use Gmail's operators itself.
- Mail is searched in the inbox, unless `all_mail` is set or the query says where (`in:`, `label:`, `from:me`). Drive files come by best match, or last changed first with `newest_first`.
- A calendar search by day always sends both ends. Google fills an open end with now or a week, so Kitty fills it with a year past the named day, or past today if that is further.
- A search that finds nothing says what it did not cover: mail outside the inbox, calendars other than the main one.
- A read returns up to 24 KB, as file reads do. The rest is saved in the chat's own download folder, which is already readable by that chat alone and cleared after a day idle.
- Contacts are searched only when `sources` names them. Google asks that a contact found this way be confirmed with the user before it is used, and the description says so.

### Limits per provider
Nine rows join `CAPABILITIES` (`config/providers/access.rs`, `bigtiny2_protocol::access`), in a group named Google: Read and Write for Gmail, Drive, Calendar and Tasks, and Read for Contacts. The map of levels is already open-ended, so no new policy shape is needed.

| | Trusted provider starts at | Untrusted |
|---|---|---|
| Read | On | Off |
| Write | Ask | Off |

- **Accounts** are switches in the same group, saved as `google_account:<id>`. A new account is off for every provider until the user picks, in the kind of dialog a new MCP server already gets. So providers that already exist gain nothing when Kitty updates, even though their Google rows are filled in from trust.
- What a call may do is the stricter of the account's switch and the service's level.
- These appear in the provider form, and in the setup form where they can only be tightened. Settings → Google links there instead of repeating them. There are no presets.
- **Full access** for a chat covers every service, but not an account switched off for that provider.
- Specialists get the stricter of both providers, as now, and Ask counts as Off for them.

### Searches across mixed levels
The strictest level must not decide for the whole call, or one service at Off would block everything.

1. Leave out what is Off, and say so in the result.
2. If anything left is Ask, show **one** card naming those services and accounts.
3. On No, search what is On and say what was left out.

"Always allow" is saved per provider, account and service, under a rule name such as `google:<account>:gmail_read`. That fits the existing `hitl_rules` table.

### The web safeguard
The most serious risk is an email that tells the model to put your mail into a web address and open it. Kitty approves web reads by itself today (`approvals::decide`).

- The first Google result in a chat marks the chat (`has_google_content` in its metadata). The mark lasts for the chat's life, is copied to a branch, and passes both ways between a chat and its specialists.
- In a marked chat, reading a web address asks first, unless that exact address was typed by the user, returned by a web search, or linked from a page already read. An address that came only from Google content asks.
- These also ask each time in a marked chat, even at On: programs run by the shell, and tools of servers the user added.
- Full access does not lift this. Where nobody can answer, the call is refused.
- Images in a reply are not a way out: the app's content policy already blocks remote ones.
- Search queries still reach the search service. That is a smaller leak, accepted and stated in the settings note.

### Memory and helper models
- Google results are stored with `no_learn`. This matters: memory learning reads the start and end of every tool result.
- The model's own reply about your mail is not a tool result, so in a marked chat the reply is marked too. What the user types is still learned.
- Chat titles and compaction notes can go to a different provider than the chat's. In a marked chat they use the local summarizer or the chat's own provider, never a third one.
- Moving a marked chat to a provider that may not read those services goes through the existing handoff question, even when both providers are trusted.

**Check:** each level for each service; an account Off; a `ref` for an account the provider may not use; a search with On, Ask and Off together; a failed service; a specialist; a scheduled run; the safeguard with an address from an email, a search, the user, and one with data added; nothing learned from a Google chat.

## As built: phases 1 and 2

Where the code differs from the text above:

- **The engine runs the sign-in**, not Kitty's Rust core. Kitty reads the client file, hands it over once, opens the address it gets back and waits. So no token ever leaves the engine, and Android needs nothing new.
- **Nothing offers write access yet.** The engine takes `can_write` and `all_files` and knows their permissions, but the forms do not show them, nor the Write rows, until Phase 3 has tools that write. Asking Google for a permission nothing uses would be worse than asking later.
- **Permissions asked for**: `gmail.modify` alone covers `gmail.compose`, and `calendar.events` alone the calendar reads, as the trial showed. `directory.readonly` (a work account's colleagues) is not asked for.
- **A new account is named by the engine** with eight letters and digits: a model copies it in every `ref`.
- **The handoff question** for a chat with Google in it is always asked, even where an answer to the trust question was remembered.
- **A cartridge run** gets the typed request and the documents given with it, not the chat, so its stages are not marked.
- **The code**: `plugins/kitty-google/` (client, sign-in, each service's queries), the engine's `google/` (accounts, tools, `guard.rs` for the web safeguard) and `routes/google.rs`, Kitty's `commands/google.rs` and `components/settings/google/`.

## Phase 3: private writes

Things only you see. They follow the provider's Write level.

| Tool | Does |
|---|---|
| `google_mail_draft` | Creates or changes a draft, replies included |
| `google_mail_organize` | Labels, archives, marks read, for up to 50 items |
| `google_drive_save` | Saves text or a file from the chat to Drive |
| `google_event_save` | Creates or changes an event with no other people on it |
| `google_task_save` | Creates, changes, completes or moves a task |

- With more than one account allowed, a new item needs `account`. Without it, the call fails and lists the choices. It never guesses.
- **Kitty decides what is private, from Google's current data, not from the model's arguments or Google's tool labels.** Google does not mark `create_event` as reaching other people, though it can invite them. Moving a file into a shared folder shares it. An event that already has guests, or a file others can see, is not private. If Kitty can't tell, it is not private.
- `google_drive_save` reads only files the chat may read.
- Ask shows a card in words: the account, what will change, and the item's real name fetched from Google, not the model's description of it.

**Check:** the private test for each tool, above all events with guests and shared folders; two accounts and no `account`; 50 items with some failing.

## Phase 4: send, invite, share, trash

| Tool | Does |
|---|---|
| `google_mail_send` | Sends a new message, a reply, a forward or a draft |
| `google_event_save` with guests, `google_event_respond` | Invites people, or answers an invitation |
| `google_drive_share` | Shares with a person or by link |
| `google_trash` | Trashes mail, files, events or tasks |

**These always ask, whatever the level, and no answer is saved.** Off still means off.

### One question, not two
- **Personal account:** Google's form is the question. Kitty shows no card of its own first. Google's rules for personal accounts ask for shared and outside changes and always for trashing.
- **Work account:** an administrator can set Google not to ask, so Kitty asks first. Google may then ask as well.
- **A send only to yourself** is private: Google doesn't ask, so it follows the provider's Write level like Phase 3.
- If a call Kitty expected Google to ask about goes through without a form, Kitty records it and asks first for that account from then on.

### Showing Google's form
- It uses the approval the chat already has: a pending action, the inline card or dialog, the notification. The pending action gains the form's text and Google's question. No new route is needed.
- The card shows the service, the account, the provider's model, and Google's message with its formatting. Links in it show their address and can't be clicked.
- The buttons are Google's **Allow once** and **Don't allow**. The "always" choices are left out (rule 3).
- After a yes, Kitty repeats the call with exactly the same arguments, which `requestState` is tied to. If Google answers with a new form, that is a new question.
- Any form other than this one choice is declined, and the model is told.
- After a no, the tool result tells the model to stop and not try another way. Google recommends this wording.
- **Several items to trash** make one card listing every one. A yes answers each item's own form.

### When nobody can answer
- A scheduled run waits ten minutes, as now, then the action is refused.
- A specialist is refused at once.
- A turn that has a form open, or has sent anything, does not move to another provider part-way.
- **A lost reply after a yes is not retried.** The email may have gone. The model is told to check Sent first.

**Check:** a fake server that returns forms: yes, no, no answer, changed arguments, a second form, an unknown form, two chats at once, stopping the turn with a form open. Then one real email to an outside address.

## Phase 5: more accounts, then Android

- **Accounts:** the data allows several from Phase 1, and this phase opens the button. A chat can be kept to chosen accounts from its ⋯ menu, which can only narrow.
- **Android:** the engine and tools are the same code, so the open question is sign-in. Google ties Android clients to one app's signing certificate, which does not suit a client each user makes. Google also blocks the local-address method for Android clients, but not by that rule for a Web application client. Try a Web client, with the listener in the app and the browser opened over it.
- If that fails, Google stays desktop-only and Settings says so on Android.

## As built: phases 3 to 5

Where the code differs from the text above:

- **Kitty always asks first** about what reaches others and about trashing, on every account, with a card that says what will happen. That yes also answers Google's first form about the same call, so there is one question whether Google asks or not. The plan let Google's form be the only question on a personal account, and learned where Google does not ask from a call that had gone through: the first such call went out with no question at all. A second form, or a form about a private change nobody was asked about, is shown in Google's words.
- **"Change…" on a card** sends the user's words to the model and does nothing at Google. It counts as an answer, not as a failed call.
- **Several forms come one at a time**, and after a no the rest are not asked. What was done by then is reported.
- **Two accounts cannot have one name**, since models tell them apart by it. Settings renames one without a new sign-in.
- **A specialist of a marked chat** runs only on a provider that may read as much of Google as the chat's own, and the decision model is not asked about anything in such a chat.
- **A reply names everyone it goes to**, taken from the email answered, so what was judged and shown is what is sent. A draft's own recipients are read from Google just before it goes.
- **Replacing a draft that has attachments is refused**: Google would drop them.
- **`google_drive_save` also renames and moves** a file, given its `ref`.
- **A list to trash shows what each thing is**, and says which ones others can see. Google's first form about each is answered by that one yes; a second form about the same thing is shown.
- **A turn's changes at Google run one after the other**, so that a second call cannot change a draft while the user reads the question about sending it.
- **Any call to Google marks the chat**, a write too.
- **A chat whose provider no longer reads Google** may have read anything before, so its specialists stay on that provider and a branch to another asks first. So does one whose past Kitty cannot read from the engine.
- **A forward lists its attachments** on the card, and the card for a draft that is only HTML says there is no plain text to show.
- **A chat's own accounts** are the session key `google_only`, applied last, after full access. A branch keeps it and specialists inherit it.
- **Android** uses a Web application client and the fixed address `http://localhost:47813/google`. Kitty holds its foreground service while the browser is in front, so Android does not freeze the process Google answers to. The picked file is read through a private copy of at most 64 KB that is removed at once. Notifications about a Google card have no Allow button there: it has to be read first.

## Still to check with a real account

1. One email to an outside address: exactly one question, and exactly one email.
2. A share, an invitation and an answer to one: does Google ask about these on a personal account?
3. Changing an account from Read only to Read and write.
4. From 2027-01-09: does the sign-in outlast eight days (`cargo run --example trial -- again`)?
5. On a phone: does Google accept the Web client, and does the browser find its way back? If not, take the Google section, tools and permission rows off Android again and say so in Settings.

---

## Not in this plan

- Google Docs, Sheets and Slides editing, and Chat. They have servers too. Reading Docs works through Drive.
- Google's combined Universal Search server, still a developer preview.
- Approval forms from other MCP servers. Phase 4's card can be reused when the engine's MCP library is updated.
- Email filters and permanent deletion.
- Gmail attachments, until Phase 0 shows how they arrive.

## Decisions to confirm

1. Full access for a chat does not open an account switched off for its provider.
2. In a chat that has read Google content, web addresses the model made up ask first, even with full access.
3. Drive starts limited to files Kitty made, with the wider permission as a separate box.

## Sources

- [Setup](https://developers.google.com/workspace/guides/configure-mcp-servers), [setup by an agent](https://developers.google.com/workspace/guides/workspace-mcp-agent-setup.md.txt), [approval forms](https://developers.google.com/workspace/guides/mcp-elicitation), [security](https://developers.google.com/workspace/guides/configure-mcp-security), [all tools](https://developers.google.com/workspace/guides/mcp-server-tools)
- [OAuth for installed apps](https://developers.google.com/identity/protocols/oauth2/native-app), [Personal mode](https://support.google.com/cloud/answer/15549945)
- [MCP 2026-07-28 over HTTP](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http), [requests that need input](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr)
