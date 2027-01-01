# Sessions

The owner's decision (2026-12-18): mek keeps the app sessions a person had open and resumes them where
they left off, from mek on the web, the desktop or the command line.

## What a session is

One window of the app as it was left: its panes as a tree of splits, what each pane showed (its path
under `/app` and how it showed it: the selected row, review's lens and scope, whether the detail was
open), which pane had the focus, which was maximized, where the tab list sat, what it pins (a `nav` line, only
when the person changed it from the default preset, so an older reader still reads the rest) and the theme. It is text
in one format, `mek_ux::session` (crates/mek-ux/src/session.rs), which the app writes, the server checks
strictly before it keeps anything, and the command line reads. Nothing else of the person's is in it:
no content of what the panes showed, only where they were.

## Where it is kept

On mek's server, per person and tenant: `PUT /api/sessions/{id}` keeps a window, `GET /api/sessions`
lists yours newest first, `GET /api/sessions/{id}` reads one. The token is a person's from
`MEK_API_TOKENS`, or what `mek auth login` got for an account with a role in some tenant
([accounts.md](accounts.md#roles-in-a-tenant)); an agent's is refused, and no one reads another's. A person keeps at most 20; the
oldest goes in the same write that keeps a new one, never on a timer (docs/hosting.md). Without
`DATABASE_URL` they are in memory and lost on a restart. Migration `000013_app_sessions` adds a table
and a sequence only, so the version before it keeps working.

## Who reads it

- **The app** keeps the focused window as a session (`session_of`) and opens one
  (`restore`): "Resume where you left off" (`inbox.resume`) and "Your sessions" (`inbox.sessions`).
  Until the app talks to the server, these say which command would run, as every app action does.
- **The command line**: `mek session list` and `mek session view ID`, whose `open:` line is the address
  of the focused pane. The MCP tools `session_list` and `session_view` answer the same, to a person's
  token only.

## Not yet

- The app sends nothing to the server until it is served with sign-in (tenants, #63); a choice such as
  the tab list's place lasts the session until then.
- Opening a whole session from an address (`/app?session=ID`) waits for the same.
