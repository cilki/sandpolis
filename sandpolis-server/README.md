## `sandpolis-server`

This subsystem implements server-related functionality: the strata that servers
arrange themselves into, the ownership of data between them, the banner a server
presents to instances that connect to it, and the user accounts clients login
to.

## Users

User accounts come from the `user` section of a realm config, which is the only
place they are ever created, changed, or removed. The global stratum server
reconciles that list into the realm database on every start: a username the
config gained is created, one it lost is deleted along with its password hash
and TOTP secret. Nothing creates a user at runtime.

```ron
(
  user: (
    // Require a TOTP secret, enrolled when a user sets their password.
    totp: false,
    users: [
      // `"layer:action"`, or `"shell:*"` for a whole layer, or `"*"` for
      // everything. There is no separate admin flag.
      (username: "admin", permissions: ["*"]),
      (username: "oncall", permissions: ["shell:*", "filesystem:session"]),
    ],
  ),
)
```

A realm whose config declares no users is **open**: the realm certificate is
the only credential, and clients connect without logging in. Agents never login
either way — their certificate is what authorizes them.

The first login under a configured username sets that account's password. It is
first-come-first-served, gated only on possession of the realm cert and the
username, so a realm that matters should have its users log in once before the
cert travels any further. With `totp: true` the same exchange hands back an
otpauth URL to enroll, which the user then proves with a code.

## User sessions

A successful login returns a session token (JWT) that the client presents as a
bearer token on every subsequent request. Its lifetime is the realm's
`token_lifetime`, 30 days when the config doesn't set one; a client may request
less and anything longer is clamped to the realm's maximum. There is no
renewal — a client caches the token and logs in again once it expires.

## Editing a realm config

`sandpolis edit` opens a realm config in `$VISUAL` (else `$EDITOR`, else `vi`).
Helix and Neovim come up with `sandpolis lsp --realm` already serving the file,
with no editor configuration; any other editor is simply run on it. The editor
works on a private copy, and the copy only replaces the config if a server could
start on it — a typo, an unknown permission, or a CA that has lost its key sends
you back to the editor instead.

```sh
# On the server's host: the file itself. It is created if it isn't there, which
# is how a realm is declared, and how its first user is made.
sandpolis edit ./data/default.realm.ron

# From anywhere else: the config of the realm this client is attached to, fetched
# from its global stratum server, edited here, and sent back.
sandpolis edit --realm ./ops.realm.pem
```

Editing the server's copy takes a login as a user holding `server:config` (or
`server:*`, or `*`), because the whole document crosses the wire, the realm CA's
private key included. An open realm has no such user, so its config can only be
edited as a file; the same goes for a client attached to a local stratum server,
which holds no realm configs.

Either way the running server keeps the realm it started with, and applies the
change at its next start. Until then it stops writing its own state back into
the file, so the edit isn't overwritten — the same as for a config edited on
disk by any other means.
