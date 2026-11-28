# popsub_auth

Users, roles, password hashing, JWTs and topic permission patterns. The transport asks this crate who a user is and whether they may subscribe or publish to a topic.

## Files

- `src/service.rs`: `AuthService` (register, login, token validation, permission checks, user management including `set_user_enabled` and `enabled_admin_count`) and `AuthConfig`, including the username and password rules and the published-defaults check.
- `src/jwt.rs`: `Claims` and `JwtService` (HS256 issue, validate, refresh).
- `src/issuer.rs`: `Issuer` (an application backend's name, algorithm and public key, from `[[server.issuers]]`) and `IssuedIdentity`. `Issuer::verify` checks a token's signature, `iss`, `exp` (no leeway, at most the configured lifetime away), `sub` and `popsub` grants. `AuthService::set_issuers`, `verify_issued`, `register_issued` and `prune_issued` keep issued users' grants in memory by username until their token expires.
- `src/permission.rs`: `TopicPermission`, `topic_matches_pattern` (the MQTT-style matcher) and `validate_pattern`, which the admin requests use to refuse patterns that could never match as intended.
- `src/store.rs`: the `UserStore` trait, `InMemoryUserStore`, password hashing with Argon2id, and `PostgresUserStore` behind the `postgres` feature. `UserStore::revision` is a number that differs after any account changes; the transport uses it (through `AuthService::users_revision`) to keep a connection's last publish permission without reading the account per message. A store bumps it after the change is in place, never before, and returns `None` (the default, and what `PostgresUserStore` does) when accounts can change without it knowing.
- `src/file_store.rs`: `FileUserStore`, accounts in one JSON file (`{"version": 1, "users": [...]}`). Every change is applied to a copy, written to a temporary file, flushed and renamed into place, and only then applied in memory. The file is mode 0600 on Unix. The binary uses it as `users.json` in the storage directory. `UserStore::backup` writes the accounts as they are into a backup directory (`write_file`, the same private atomic write); the default writes nothing and returns false. `AuthService::backup_users` calls it.
- `src/user.rs`: `User` and `Role` (`Admin`, `User` with topic permissions, `ReadOnly`).
- `src/error.rs`: `AuthError`.

## Invariants

- Defaults are closed: `allow_registration` is false and self-registered users get no topics (`DefaultUserRole::LimitedAccess(vec![])`). Keep it that way.
- Permissions are read from the store on every check, never from the token's `role` claim, so disabling a user or changing a role takes effect immediately. The exception is a user signed in with an issuer's token (`<issuer>:<sub>`, `is_issued_username`): they have no account, and `can_subscribe` and `can_publish` read the grants of their live token instead. They are never admins.
- `users_revision` folds in a count of issued grant changes, so a connection's remembered publish permission is checked again when an issued user's grants change.
- Only `+` (one level) and `#` (the rest) are wildcards. `*` is literal.
- Registration errors that reveal whether a username exists (`UserAlreadyExists`) must not reach clients verbatim. The transport maps them to "registration failed".
- Passwords are only ever stored as Argon2id hashes.

## Gotchas

- The in-memory store is rebuilt on every start: self-registered users vanish on restart, and the admin is recreated from config.
- `AuthService` methods take `&self` and the store locks internally, so share it as `Arc<AuthService>`; don't wrap it in another lock.
- There is one way to build it: `with_store(config, store)` (or `new(config)`, which uses an in-memory store). Both create the configured admin if it's missing.
- `AuthConfig`'s `Debug` redacts the secret and admin password. Keep it that way if fields are added.
- Log usernames only through `popsub_utils::pii::pii`, as a field (`username = %pii(username)`), never inside the message text. `AuthError`'s messages carry usernames, so log `e.kind()` rather than `%e` wherever the error could be about a person.
- `User::token_version` is carried in tokens as `ver`. `update_user_password` bumps it; `refresh_token` and the transport's `auth` refuse a token whose `ver` differs. Any new way to change a password must bump it too.
- `refresh_token` checks the user still exists and is enabled; `validate_token` doesn't, because permission checks look the user up anyway.
- The Postgres store compiles in CI (`--all-features`) but is never run against a database.

## Tests

- `make test-crate CRATE=popsub_auth`. Argon2 hashing makes these slower than the other crates.
