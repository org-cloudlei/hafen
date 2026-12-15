# Developer ID signing smoke test

A manual GitHub Actions workflow ([`signing-smoke.yml`](../../.github/workflows/signing-smoke.yml))
that proves Hafen can sign and notarize a macOS binary in CI (#33): it builds `hafend` from
`main`, signs it with a **Developer ID Application** certificate (hardened runtime, secure
timestamp, `crates/hafend/entitlements.plist`, identifier `dev.hafen.hafend`), submits it to
Apple's notary service with an **App Store Connect API key**, and verifies the signature, the
team, the entitlements and the online notarization ticket.

It is a smoke test, not a release path. It publishes nothing: no GitHub release, no `.dmg` or
`.pkg`, no stapling, no Homebrew cask, and the signed binary is not uploaded (it stays on the
ephemeral runner). The run keeps only a report artifact: `SHA256SUMS`, the notary service's
result and log (JSON) and the verification output. Packaging and distribution are Phase 3
(PLAN.md chapter 13).

| File | Purpose |
|---|---|
| `sign-smoke.sh` | All steps as subcommands: `check-context`, `check-environment`, `sign`, `notarize`, `verify`, `cleanup` |
| `test.sh` | Local dry test on a Mac: no Apple account, no real certificate, no network |
| `fixtures/` | Environment API answers for the `check-environment` tests |

## Safety design

- **Trigger:** `workflow_dispatch` only, no inputs. Both jobs run only when the ref is
  `refs/heads/main`, the repository is `org-cloudlei/hafen` (never a fork) and the repository
  variable `HAFEN_SIGNING_SMOKE` is `enabled`. Pull requests, forks and other branches cannot
  reach the job or its secrets. `check-context` checks the same again inside the job, and that
  the checkout is the dispatched commit.
- **Protected environment:** the credentials are secrets of the `apple-signing` environment,
  never repository or organization secrets. GitHub releases them only to a job that names the
  environment and only after a required reviewer approved the run. Before that job starts, the
  `guard` job reads the environment through the API and stops unless it has at least one
  required reviewer and allows deployments only from the branch `main` (it warns when
  self-review or administrator bypass is allowed).
- **Least privilege:** `permissions: {}` at the top; `contents: read` for the signing job,
  `contents: read` + `actions: read` for the guard. `persist-credentials: false`. No caches
  (a cache written elsewhere must never feed a signing build) and no third-party actions; the
  two GitHub actions are pinned by commit SHA like everywhere else.
- **Key material lifetime:** the `.p12` is decoded into a `0700` directory under `RUNNER_TEMP`,
  imported into a throwaway keychain with a random password and deleted right away; the keychain
  is deleted at the end of the `sign` step (also on failure, via `trap`). The `.p8` API key
  exists only during the `notarize` step. A final `cleanup` step (`if: always()`) removes
  anything left. The keychain is added to the runner's keychain search list only on GitHub
  Actions, so codesign can complete the certificate chain, and the list is restored afterwards.
- **No secret values in logs:** the scripts print variable names, never values. GitHub masks
  the secrets themselves; the dry test checks that neither the certificate password nor any part
  of the base64 payloads appears in the output. Caveat: `security import -P` receives the `.p12`
  password as an argument, visible to other processes of the same ephemeral runner during that
  call.
- **No test shortcuts in CI:** `--test-identity` (self-signed identity, no Developer ID checks)
  is refused when `GITHUB_ACTIONS=true`.

## What `verify` checks

1. `codesign --verify --strict` passes (the binary is intact).
2. Hardened runtime is on; the signature is not ad hoc; the identifier is `dev.hafen.hafend`.
3. The signature satisfies Apple's Developer ID requirement
   (`anchor apple generic`, Developer ID CA, Developer ID Application leaf) for the expected
   team (`certificate leaf[subject.OU]`), `TeamIdentifier` matches, and it carries a secure
   timestamp (`Timestamp=`, not just `Signed Time=`).
4. The embedded entitlements equal `crates/hafend/entitlements.plist`.
5. With `--notarized`: `codesign --verify --check-notarization -R=notarized` finds the ticket
   online (retried for up to about two minutes while it propagates). A bare Mach-O cannot be
   stapled, so Gatekeeper looks the ticket up online the same way.

## Local dry test

```sh
release/signing/test.sh                                  # small test binary, about 5 s
cargo build --release -p hafend && release/signing/test.sh --binary target/release/hafend
```

It creates a one-day self-signed code signing certificate and a keychain in its own temp
directory (never in the keychain search list), signs a copy of the binary (the input is left
unchanged), runs every refusal path (dispatch context, environment protection fixtures, missing
or broken credentials, Developer ID requirement, wrong team, identifier, entitlements, tampered,
ad-hoc and non-hardened binaries), runs `notarize` against a stub `xcrun` (key file mode,
arguments, Accepted and Invalid answers, key removal) and checks that nothing is left behind.

`verify`'s Developer ID and notarization checks can also be run against any binary that someone
else signed with Developer ID and notarized (read-only, needs network):

```sh
HAFEN_SIGN_TEST_REFERENCE=/path/to/notarized-cli HAFEN_SIGN_TEST_REFERENCE_TEAM=<its team ID> \
  release/signing/test.sh
```

## Operator setup

Do these in order. Until the last step every job of the workflow is skipped.

### 1. Apple Developer Program

1. Enroll the organization (not a personal account) in the
   [Apple Developer Program](https://developer.apple.com/programs/enroll/); an organization
   needs a D-U-N-S number. Note the **Team ID** (10 characters, Membership details).
2. As the **Account Holder** (only they can create Developer ID certificates), create a
   **Developer ID Application** certificate (Certificates, IDs & Profiles → Certificates → +,
   G2 Sub-CA) from a certificate signing request made on a trusted Mac. Use a certificate
   dedicated to CI, so it can be revoked without touching any other one (an account can hold
   only a few Developer ID Application certificates).
3. In Keychain Access export the certificate **with its private key** as a `.p12` with a long
   random password. Keep the file and password only in the team's password manager.
4. In App Store Connect → Users and Access → Integrations → **Team Keys**, create an API key
   with the **Developer** role (enough for notarization). Download the `.p8` (only possible
   once) and note its **Key ID** and the **Issuer ID**.

### 2. GitHub environment (before any secret)

Settings → Environments → New environment `apple-signing`:

- **Required reviewers:** at least one maintainer. With more than one maintainer, also turn on
  *Prevent self-review*.
- **Deployment branches and tags:** *Selected branches and tags*, exactly one rule: branch
  `main`. No tags, no patterns.
- *Allow administrators to bypass configured protection rules:* off, if the team allows it.

A workflow that names an environment that does not exist yet creates it without protection.
The repository variable from step 4 keeps the workflow off until this is done, and `guard`
refuses an unprotected environment anyway.

### 3. Secrets and variable of the environment

| Name | Kind | Value |
|---|---|---|
| `APPLE_DEVELOPER_ID_P12_BASE64` | environment secret | the `.p12`, base64 |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | environment secret | its export password |
| `APPLE_NOTARY_API_KEY_P8_BASE64` | environment secret | the App Store Connect `.p8`, base64 |
| `APPLE_NOTARY_API_KEY_ID` | environment secret | the API key's Key ID (10 characters) |
| `APPLE_NOTARY_API_ISSUER_ID` | environment secret | the Issuer ID (UUID) |
| `APPLE_TEAM_ID` | environment variable | the Team ID (not secret; checked against the certificate) |

Set the secrets from a trusted Mac without echoing them (each command reads standard input):

```sh
base64 -i DeveloperID.p12 | gh secret set APPLE_DEVELOPER_ID_P12_BASE64 --env apple-signing
gh secret set APPLE_DEVELOPER_ID_P12_PASSWORD --env apple-signing      # prompts
base64 -i AuthKey_XXXXXXXXXX.p8 | gh secret set APPLE_NOTARY_API_KEY_P8_BASE64 --env apple-signing
gh secret set APPLE_NOTARY_API_KEY_ID --env apple-signing              # prompts
gh secret set APPLE_NOTARY_API_ISSUER_ID --env apple-signing           # prompts
gh variable set APPLE_TEAM_ID --env apple-signing --body XXXXXXXXXX
```

Then delete the local `.p12`/`.p8` copies that are not in the password manager.

### 4. Turn it on and run it

```sh
gh variable set HAFEN_SIGNING_SMOKE --body enabled
```

Actions → *Signing smoke test* → *Run workflow* on `main`, then approve the `apple-signing`
deployment. A green run means: `guard` accepted the environment, `sign` produced a Developer
ID signature that verifies, the notary service answered `Accepted`, and `verify --notarized`
found the ticket online. The run summary shows the checksums and the notary status; the
`signing-smoke-report` artifact holds the notary log and the verification output.

### Turning it off, rotation and cleanup

- Off: `gh variable delete HAFEN_SIGNING_SMOKE` (every job is skipped again).
- Rotate or remove the API key: revoke it in App Store Connect (Team Keys), then
  `gh secret delete APPLE_NOTARY_API_KEY_P8_BASE64 --env apple-signing` (and the ID secrets),
  or set the new values.
- Certificate: if it may have leaked, revoke it in the developer portal (and tell Apple
  Developer Support if code was signed by someone else); revocation can affect everything ever
  signed with it, which for a CI-only certificate used by this smoke test is nothing shipped.
  Then delete or replace both `APPLE_DEVELOPER_ID_P12_*` secrets.
- Everything: delete the environment `apple-signing` (removes its secrets and variable) and the
  repository variable.

## Status

Prepared and dry-tested without credentials. Outstanding live checks, which need the Apple
Developer Program membership and a maintainer: the environment and secrets exist as above;
`guard` reads the environment with the job token (`actions: read`); a dispatched run on `main`
passes `sign`, `notarize` (`Accepted`) and `verify --notarized`; a run from another branch is
skipped. Not covered: stapled `.dmg`/`.pkg`, Homebrew cask, `com.apple.vm.networking` (needs
Apple's approval first), the privileged helper's signing (SMAppService).
