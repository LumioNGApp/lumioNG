> [!NOTE]
> LumioNG is in early development: some features may have bugs or not work in every setup yet.
> Please [report problems or suggest improvements](https://github.com/LumioNGApp/lumioNG/issues) —
> feedback decides what gets fixed first. All features are free, with no Pro tier.

## Downloads

| OS | Installer | Portable (no install) |
|---|---|---|
| **Windows 10/11** (x64) | `lumio-ng_{{VERSION}}_x64-setup.exe` or `lumio-ng_{{VERSION}}_x64_en-US.msi` | `LumioNG_{{VERSION}}_x64_portable.zip` |
| **macOS 10.13+** (Apple Silicon + Intel) | `LumioNG_{{VERSION}}_universal.dmg` | `LumioNG_{{VERSION}}_universal_portable.app.zip` |
| **Linux** (x64) | `lumio-ng_{{VERSION}}_amd64.deb` (Debian/Ubuntu); other distros: use the AppImage | `lumio-ng_{{VERSION}}_x86_64.AppImage` |

### First launch

- **Windows:** the builds are not code-signed yet, so SmartScreen may say "Windows protected your PC".
  Click **More info → Run anyway**.
- **macOS:** the app is not notarized yet. Open it once with right-click → **Open**, or allow it in
  **System Settings → Privacy & Security → Open Anyway**. If macOS says the app "is damaged", run
  `xattr -cr /Applications/LumioNG.app`.
- **Linux AppImage:** `chmod +x lumio-ng_*.AppImage` and run it (glibc 2.35+: Ubuntu 22.04+, Debian 12+,
  Fedora 36+).

Portable builds still keep settings and saved connections in your user profile, the same place as
the installed app.

### Upgrading from 0.6.x

Connections, settings and the audit log are kept. The interface language is reset once to your system
language; pick it again in the menu if needed.

## What's new

<!-- Write the changes for this release here before publishing. -->

LumioNG 0.8.0 is about safety: it fixes many bugs that could lose data or expose secrets, some of them
present since 0.6.x. **Updating is recommended for everyone.**

### Your data

- **Editing:** a cell, a document or a staged edit is no longer written over a change someone else made
  meanwhile. Fields of hidden columns are kept when you save a document. Line endings of long strings are kept.
- **Undo:** entries of a closed connection are dropped, and a delete that cannot be undone asks again first.
- **Compare and sync:** a filtered sync no longer deletes documents the source still has, and nothing is
  deleted after a failed write. Ignored fields keep the target's values.
- **Import and export:** cancelling an export keeps the file that was there. Exact numbers, binary values,
  mongodump validators and column names with dots survive. Rows and statements that cannot be read are reported.
- **Indexes and validators:** a new index no longer picks up options (such as a TTL) left from another one,
  and the validator editor keeps validation levels it does not know.
- **Tabs and drafts:** unsaved documents ask before closing, and tabs of a connection that failed to reopen
  are kept. Two windows no longer overwrite each other's settings and saved queries.

### Security

- Passwords are never stored in a weaker form when the system keychain refuses them: the app tells you.
- Secrets no longer end up in connection labels, plain-text connection options, query history or exported settings.
- **MCP:** hidden fields can no longer be read through projections, expressions, errors or index definitions.
- **SSH:** a host key that cannot be saved blocks the connection instead of going unchecked next time.
- Scripts cannot get past read-only connections with `$out`, `$merge` or bulk commands, and those writes are audited.

### Queries

- **Pipeline builder:** reworked. Inputs keep focus while typing, new stages open as forms, half-typed rows are
  kept, previews wait for you to finish typing, and the database chosen in the script is kept.
- **Scripts:** numbers and dates behave as in mongosh, cursors return every document, options such as
  `collation` and `hint` are applied, and Stop also stops the work on the server.
- Moving a `$match` first is offered only when it cannot change the results.

### Worth knowing

- Scripts that contain a password are not kept in the query history.
- Exported settings no longer include query history, filter history and view presets.
