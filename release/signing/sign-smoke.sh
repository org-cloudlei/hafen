#!/bin/bash
# Developer ID signing + notarization smoke test for hafend (#33).
#
# Used by .github/workflows/signing-smoke.yml and by the local dry test (test.sh). Every step is
# a subcommand, so the workflow keeps key material only for the step that needs it:
#
#   check-context                     refuse anything but a manual dispatch of main in the
#                                     upstream repository (defence in depth behind the job's `if`)
#   check-environment [--name N] [--fixture DIR]
#                                     refuse to continue unless GitHub environment N (default
#                                     apple-signing) requires reviewers and deploys only from main
#   sign --binary P --entitlements P --identifier ID --work DIR [--test-identity]
#                                     import the certificate into a throwaway keychain, sign a
#                                     copy of P into DIR/out, verify it, delete the keychain
#   notarize --work DIR               submit DIR/out/<binary> to Apple's notary service and wait
#   verify --binary P [--team-id T | --test-identity] [--entitlements P] [--identifier ID]
#          [--notarized]              check signature, Developer ID chain, team, hardened runtime,
#                                     secure timestamp, entitlements and (online) notarization
#   cleanup --work DIR                remove any key material or keychain left in DIR
#
# Inputs come from the environment and are never printed:
#   sign:     HAFEN_SIGN_P12_BASE64, HAFEN_SIGN_P12_PASSWORD, HAFEN_SIGN_TEAM_ID
#   notarize: HAFEN_NOTARY_KEY_BASE64, HAFEN_NOTARY_KEY_ID, HAFEN_NOTARY_ISSUER_ID
#
# --test-identity accepts an untrusted (self-signed) identity and skips the Developer ID checks.
# It exists for the local dry test only and is refused on GitHub Actions.
#
# Operator guide: release/signing/README.md.

set -euo pipefail

readonly DEFAULT_REPOSITORY="org-cloudlei/hafen"
readonly DEFAULT_ENVIRONMENT="apple-signing"
# Apple's OIDs: 1.2.840.113635.100.6.2.6 marks the Developer ID CA, ...6.1.13 a Developer ID
# Application leaf certificate. This is the requirement Gatekeeper applies to Developer ID code.
readonly DEVELOPER_ID_REQUIREMENT='anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists'
readonly NOTARY_TIMEOUT="${HAFEN_NOTARY_TIMEOUT:-45m}"
# A fresh ticket can take a moment to become visible to the online check.
readonly NOTARIZED_ATTEMPTS="${HAFEN_NOTARIZED_ATTEMPTS:-6}"
readonly NOTARIZED_DELAY="${HAFEN_NOTARIZED_DELAY:-20}"

log() { printf 'sign-smoke: %s\n' "$*" >&2; }
die() {
    printf 'sign-smoke: error: %s\n' "$*" >&2
    exit 1
}

# Fails unless the named variables are set and non-empty. Prints names only, never values.
require_env() {
    local missing="" name
    for name in "$@"; do
        if [ -z "${!name:-}" ]; then
            missing="$missing $name"
        fi
    done
    [ -z "$missing" ] || die "missing required environment variable(s):$missing"
}

on_github_actions() { [ "${GITHUB_ACTIONS:-}" = "true" ]; }

# A Developer ID team ID is ten upper-case letters or digits.
valid_team_id() { [[ "$1" =~ ^[A-Z0-9]{10}$ ]]; }

# Writes base64 text from the named variable to a 0600 file. Fails on invalid or empty input.
decode_secret() {
    local name="$1" dest="$2"
    (
        umask 077
        printf '%s' "${!name}" | base64 --decode >"$dest" 2>/dev/null
    ) || die "$name is not valid base64"
    [ -s "$dest" ] || die "$name decodes to nothing"
}

# --- check-context ---------------------------------------------------------------------------

cmd_check_context() {
    local expected="${HAFEN_SIGN_REPOSITORY:-$DEFAULT_REPOSITORY}"
    [ "${GITHUB_EVENT_NAME:-}" = "workflow_dispatch" ] ||
        die "runs only on workflow_dispatch (event: ${GITHUB_EVENT_NAME:-unset})"
    [ "${GITHUB_REF:-}" = "refs/heads/main" ] ||
        die "runs only from refs/heads/main (ref: ${GITHUB_REF:-unset})"
    [ "${GITHUB_REPOSITORY:-}" = "$expected" ] ||
        die "runs only in $expected (repository: ${GITHUB_REPOSITORY:-unset})"
    if [ -n "${GITHUB_SHA:-}" ]; then
        local head
        head="$(git rev-parse HEAD)"
        [ "$head" = "$GITHUB_SHA" ] || die "checkout $head is not the dispatched commit $GITHUB_SHA"
    fi
    log "context ok: manual dispatch of main in $expected"
}

# --- check-environment -----------------------------------------------------------------------

cmd_check_environment() {
    local name="$DEFAULT_ENVIRONMENT" fixture="" env_json policies_json
    while [ $# -gt 0 ]; do
        case "$1" in
        --name) name="$2"; shift 2 ;;
        --fixture) fixture="$2"; shift 2 ;;
        *) die "check-environment: unknown argument $1" ;;
        esac
    done
    if [ -n "$fixture" ]; then
        env_json="$(cat "$fixture/environment.json")"
        policies_json="$(cat "$fixture/branch-policies.json")"
    else
        local repo="${GITHUB_REPOSITORY:-$DEFAULT_REPOSITORY}"
        env_json="$(gh api "repos/$repo/environments/$name")" ||
            die "environment $name not found or not readable"
        policies_json='{"branch_policies":[]}'
        if [ "$(jq -r '.deployment_branch_policy.custom_branch_policies // false' <<<"$env_json")" = "true" ]; then
            policies_json="$(gh api "repos/$repo/environments/$name/deployment-branch-policies")" ||
                die "deployment branch policies of $name not readable"
        fi
    fi

    local reviewers custom protected branches self_review admin_bypass
    reviewers="$(jq '[.protection_rules[]? | select(.type == "required_reviewers") | .reviewers[]?] | length' <<<"$env_json")"
    custom="$(jq -r '.deployment_branch_policy.custom_branch_policies // false' <<<"$env_json")"
    protected="$(jq -r '.deployment_branch_policy.protected_branches // false' <<<"$env_json")"
    branches="$(jq -c '[.branch_policies[]? | {name, type: (.type // "branch")}]' <<<"$policies_json")"
    self_review="$(jq -r '[.protection_rules[]? | select(.type == "required_reviewers") | .prevent_self_review][0] // false' <<<"$env_json")"
    # `//` would turn an explicit false into the default, so compare instead.
    admin_bypass="$(jq -r 'if .can_admins_bypass == false then "false" else "true" end' <<<"$env_json")"

    local failed=0
    if [ "$reviewers" -lt 1 ]; then
        log "environment $name: no required reviewers"
        failed=1
    fi
    if [ "$custom" != "true" ] || [ "$protected" != "false" ]; then
        log "environment $name: deployments must be limited to selected branches (main only)"
        failed=1
    elif [ "$branches" != '[{"name":"main","type":"branch"}]' ]; then
        log "environment $name: allowed deployment refs are $branches, expected only branch main"
        failed=1
    fi
    [ "$failed" -eq 0 ] || die "environment $name is not protected; see release/signing/README.md"
    [ "$self_review" = "true" ] ||
        log "warning: environment $name lets the person who dispatched the run approve it"
    [ "$admin_bypass" = "false" ] ||
        log "warning: environment $name lets administrators bypass its protection rules"
    log "environment $name ok: $reviewers required reviewer(s), deploys only from main"
}

# --- sign ------------------------------------------------------------------------------------

KEYCHAIN=""
SEARCH_LIST_CHANGED=0
SEARCH_LIST=()

# Deletes the throwaway keychain and restores the user keychain search list, if it was changed.
release_keychain() {
    if [ "$SEARCH_LIST_CHANGED" -eq 1 ]; then
        if [ "${#SEARCH_LIST[@]}" -gt 0 ]; then
            security list-keychains -d user -s "${SEARCH_LIST[@]}" || true
        else
            security list-keychains -d user -s || true
        fi
        SEARCH_LIST_CHANGED=0
    fi
    if [ -n "$KEYCHAIN" ] && [ -e "$KEYCHAIN" ]; then
        security delete-keychain "$KEYCHAIN" 2>/dev/null || rm -f "$KEYCHAIN"
    fi
    KEYCHAIN=""
}

cmd_sign() {
    local binary="" entitlements="" identifier="" work="" test_identity=0
    while [ $# -gt 0 ]; do
        case "$1" in
        --binary) binary="$2"; shift 2 ;;
        --entitlements) entitlements="$2"; shift 2 ;;
        --identifier) identifier="$2"; shift 2 ;;
        --work) work="$2"; shift 2 ;;
        --test-identity) test_identity=1; shift ;;
        *) die "sign: unknown argument $1" ;;
        esac
    done
    if [ -z "$binary" ] || [ -z "$entitlements" ] || [ -z "$identifier" ] || [ -z "$work" ]; then
        die "sign needs --binary, --entitlements, --identifier and --work"
    fi
    [ -f "$binary" ] || die "binary $binary not found"
    [ -f "$entitlements" ] || die "entitlements $entitlements not found"
    if [ "$test_identity" -eq 1 ] && on_github_actions; then
        die "--test-identity is for the local dry test only"
    fi
    require_env HAFEN_SIGN_P12_BASE64 HAFEN_SIGN_P12_PASSWORD HAFEN_SIGN_TEAM_ID
    valid_team_id "$HAFEN_SIGN_TEAM_ID" || die "HAFEN_SIGN_TEAM_ID is not a ten-character team ID"
    plutil -lint -s "$entitlements" || die "entitlements $entitlements are not a valid plist"

    mkdir -p "$work/secrets" "$work/out"
    chmod 700 "$work/secrets"
    work="$(cd "$work" && pwd)"
    KEYCHAIN="$work/secrets/signing.keychain-db"
    local p12="$work/secrets/identity.p12" keychain_password
    trap 'release_keychain; rm -f "'"$p12"'"' EXIT
    trap 'exit 130' INT TERM

    decode_secret HAFEN_SIGN_P12_BASE64 "$p12"
    keychain_password="$(openssl rand -hex 24)"
    security create-keychain -p "$keychain_password" "$KEYCHAIN"
    security set-keychain-settings -lut 3600 "$KEYCHAIN"
    security unlock-keychain -p "$keychain_password" "$KEYCHAIN"
    security import "$p12" -k "$KEYCHAIN" -f pkcs12 -P "$HAFEN_SIGN_P12_PASSWORD" \
        -T /usr/bin/codesign >/dev/null 2>&1 ||
        die "cannot import the certificate (wrong HAFEN_SIGN_P12_PASSWORD or not a PKCS#12 file)"
    rm -f "$p12"
    # Lets codesign use the key without a GUI prompt.
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" \
        "$KEYCHAIN" >/dev/null 2>&1
    if on_github_actions; then
        # codesign completes the certificate chain from the search list. Add the keychain on the
        # ephemeral runner only, and restore the list afterwards anyway.
        local line
        SEARCH_LIST=()
        while IFS= read -r line; do
            line="${line#"${line%%[![:space:]]*}"}"
            line="${line#\"}"
            line="${line%\"}"
            [ -z "$line" ] || SEARCH_LIST+=("$line")
        done < <(security list-keychains -d user)
        SEARCH_LIST_CHANGED=1
        if [ "${#SEARCH_LIST[@]}" -gt 0 ]; then
            security list-keychains -d user -s "$KEYCHAIN" "${SEARCH_LIST[@]}"
        else
            security list-keychains -d user -s "$KEYCHAIN"
        fi
    fi

    # Pick the signing identity: one Developer ID Application identity of the expected team, or
    # with --test-identity the only identity in the keychain, valid or not.
    local identities hash count
    if [ "$test_identity" -eq 1 ]; then
        identities="$(security find-identity -p codesigning "$KEYCHAIN" |
            sed -n 's/^ *[0-9][0-9]*) \([0-9A-F]\{40\}\) .*/\1/p' | sort -u)"
    else
        identities="$(security find-identity -v -p codesigning "$KEYCHAIN" |
            grep -F "\"Developer ID Application: " | grep -F "($HAFEN_SIGN_TEAM_ID)\"" |
            sed -n 's/^ *[0-9][0-9]*) \([0-9A-F]\{40\}\) .*/\1/p' | sort -u || true)"
    fi
    count="$(printf '%s' "$identities" | grep -c . || true)"
    [ "$count" -eq 1 ] ||
        die "expected exactly one valid Developer ID Application identity of team $HAFEN_SIGN_TEAM_ID, found $count"
    hash="$identities"

    local name signed timestamp="--timestamp"
    name="$(basename "$binary")"
    signed="$work/out/$name"
    cp "$binary" "$signed"
    printf '%s\n' "$name" >"$work/signed-binary"
    # The self-signed test identity gets no secure timestamp: Apple's server needs no account,
    # but the dry test must work offline.
    [ "$test_identity" -eq 0 ] || timestamp="--timestamp=none"
    codesign --force --sign "$hash" --keychain "$KEYCHAIN" --options runtime "$timestamp" \
        --identifier "$identifier" --entitlements "$entitlements" "$signed"
    release_keychain
    trap - EXIT INT TERM
    log "signed $signed"

    if [ "$test_identity" -eq 1 ]; then
        cmd_verify --binary "$signed" --test-identity --entitlements "$entitlements" \
            --identifier "$identifier"
    else
        cmd_verify --binary "$signed" --team-id "$HAFEN_SIGN_TEAM_ID" \
            --entitlements "$entitlements" --identifier "$identifier"
    fi
}

# --- notarize --------------------------------------------------------------------------------

cmd_notarize() {
    local work=""
    while [ $# -gt 0 ]; do
        case "$1" in
        --work) work="$2"; shift 2 ;;
        *) die "notarize: unknown argument $1" ;;
        esac
    done
    [ -n "$work" ] || die "notarize needs --work"
    [ -s "$work/signed-binary" ] || die "no signed binary in $work (run sign first)"
    require_env HAFEN_NOTARY_KEY_BASE64 HAFEN_NOTARY_KEY_ID HAFEN_NOTARY_ISSUER_ID
    [[ "$HAFEN_NOTARY_KEY_ID" =~ ^[A-Z0-9]{10}$ ]] ||
        die "HAFEN_NOTARY_KEY_ID is not a ten-character App Store Connect key ID"
    [[ "$HAFEN_NOTARY_ISSUER_ID" =~ ^[0-9a-fA-F-]{36}$ ]] ||
        die "HAFEN_NOTARY_ISSUER_ID is not an App Store Connect issuer UUID"

    work="$(cd "$work" && pwd)"
    local signed
    signed="$work/out/$(head -n 1 "$work/signed-binary")"
    [ -f "$signed" ] || die "signed binary $signed is missing"
    local name zip result="$work/out/notary-result.json" notary_log="$work/out/notary-log.json"
    name="$(basename "$signed")"
    zip="$work/out/$name.zip"

    mkdir -p "$work/secrets"
    chmod 700 "$work/secrets"
    local key="$work/secrets/notary-key.p8"
    trap 'rm -f "'"$key"'"' EXIT
    trap 'exit 130' INT TERM
    decode_secret HAFEN_NOTARY_KEY_BASE64 "$key"
    grep -q -- "-----BEGIN PRIVATE KEY-----" "$key" ||
        die "HAFEN_NOTARY_KEY_BASE64 is not an App Store Connect API key (.p8)"

    rm -f "$zip"
    ditto -c -k "$signed" "$zip"
    shasum -a 256 "$signed" "$zip" | sed "s|$work/out/||" >"$work/out/SHA256SUMS"
    log "submitting $name.zip to the notary service (waits up to $NOTARY_TIMEOUT)"
    local rc=0
    xcrun notarytool submit "$zip" --key "$key" --key-id "$HAFEN_NOTARY_KEY_ID" \
        --issuer "$HAFEN_NOTARY_ISSUER_ID" --wait --timeout "$NOTARY_TIMEOUT" \
        --output-format json >"$result" || rc=$?
    local id status
    id="$(jq -r '.id // empty' "$result" 2>/dev/null || true)"
    status="$(jq -r '.status // empty' "$result" 2>/dev/null || true)"
    if [ -n "$id" ]; then
        xcrun notarytool log "$id" --key "$key" --key-id "$HAFEN_NOTARY_KEY_ID" \
            --issuer "$HAFEN_NOTARY_ISSUER_ID" "$notary_log" >/dev/null ||
            log "warning: could not fetch the notary log of submission $id"
    fi
    rm -f "$key"
    trap - EXIT INT TERM
    if [ "$status" != "Accepted" ]; then
        [ ! -s "$notary_log" ] || jq '{status, statusSummary, issues}' "$notary_log" >&2 || true
        die "notarization of submission ${id:-<none>} ended with status ${status:-unknown} (notarytool exit $rc)"
    fi
    log "notarization accepted (submission $id)"
}

# --- verify ----------------------------------------------------------------------------------

cmd_verify() {
    local binary="" team="" entitlements="" identifier="" notarized=0 test_identity=0
    while [ $# -gt 0 ]; do
        case "$1" in
        --binary) binary="$2"; shift 2 ;;
        --team-id) team="$2"; shift 2 ;;
        --entitlements) entitlements="$2"; shift 2 ;;
        --identifier) identifier="$2"; shift 2 ;;
        --notarized) notarized=1; shift ;;
        --test-identity) test_identity=1; shift ;;
        *) die "verify: unknown argument $1" ;;
        esac
    done
    [ -n "$binary" ] || die "verify needs --binary"
    [ -f "$binary" ] || die "binary $binary not found"
    if [ "$test_identity" -eq 1 ]; then
        ! on_github_actions || die "--test-identity is for the local dry test only"
        if [ -n "$team" ] || [ "$notarized" -eq 1 ]; then
            die "--test-identity cannot be combined with --team-id or --notarized"
        fi
    else
        [ -n "$team" ] || die "verify needs --team-id (or --test-identity)"
        valid_team_id "$team" || die "--team-id is not a ten-character team ID"
    fi

    codesign --verify --strict --verbose=2 "$binary" 2>&1 | sed 's/^/  /' >&2 ||
        die "$binary: signature does not verify"
    local details
    details="$(codesign --display --verbose=4 "$binary" 2>&1)" ||
        die "$binary: cannot read its signature"

    grep -q '^CodeDirectory .*flags=0x[0-9a-f]*(.*runtime.*)' <<<"$details" ||
        die "$binary: hardened runtime is not enabled"
    if grep -q '^Signature=adhoc' <<<"$details"; then
        die "$binary: ad-hoc signature"
    fi
    if [ -n "$identifier" ]; then
        grep -qxF "Identifier=$identifier" <<<"$details" ||
            die "$binary: identifier is not $identifier"
    fi

    if [ "$test_identity" -eq 0 ]; then
        codesign --verify --strict -R="$DEVELOPER_ID_REQUIREMENT and certificate leaf[subject.OU] = \"$team\"" \
            "$binary" 2>/dev/null ||
            die "$binary: not signed by a Developer ID Application certificate of team $team"
        grep -qxF "TeamIdentifier=$team" <<<"$details" || die "$binary: team identifier is not $team"
        grep -q '^Authority=Developer ID Application: ' <<<"$details" ||
            die "$binary: leaf authority is not Developer ID Application"
        # "Timestamp=" is a secure timestamp from Apple; "Signed Time=" is the local clock only,
        # which notarization rejects.
        grep -q '^Timestamp=' <<<"$details" || die "$binary: no secure timestamp"
    fi

    if [ -n "$entitlements" ]; then
        local want have
        want="$(plutil -convert json -o - "$entitlements" | jq -S .)" ||
            die "cannot read entitlements $entitlements"
        have="$(codesign --display --entitlements - --xml "$binary" 2>/dev/null |
            plutil -convert json -o - - | jq -S .)" ||
            die "$binary: cannot read its entitlements"
        [ "$want" = "$have" ] || die "$binary: entitlements differ from $entitlements: $have"
    fi

    if [ "$notarized" -eq 1 ]; then
        local attempt=1
        until codesign --verify --strict --check-notarization -R='notarized' "$binary" 2>/dev/null; do
            [ "$attempt" -lt "$NOTARIZED_ATTEMPTS" ] ||
                die "$binary: no notarization ticket found online after $attempt attempts"
            log "notarization ticket not visible yet (attempt $attempt), retrying in ${NOTARIZED_DELAY}s"
            sleep "$NOTARIZED_DELAY"
            attempt=$((attempt + 1))
        done
    fi

    grep -E '^(Identifier|Format|CodeDirectory|Authority|Timestamp|TeamIdentifier|Signed Time)=' \
        <<<"$details" | sed 's/^/  /' >&2 || true
    local what="signature"
    [ "$test_identity" -eq 1 ] && what="signature (untrusted test identity)"
    [ "$notarized" -eq 1 ] && what="$what + notarization"
    log "verified $what of $binary"
}

# --- cleanup ---------------------------------------------------------------------------------

cmd_cleanup() {
    local work=""
    while [ $# -gt 0 ]; do
        case "$1" in
        --work) work="$2"; shift 2 ;;
        *) die "cleanup: unknown argument $1" ;;
        esac
    done
    [ -n "$work" ] || die "cleanup needs --work"
    [ -d "$work/secrets" ] || {
        log "nothing to clean up in $work"
        return 0
    }
    local keychain="$work/secrets/signing.keychain-db"
    if [ -e "$keychain" ]; then
        security delete-keychain "$keychain" 2>/dev/null || true
    fi
    rm -rf "$work/secrets"
    log "removed key material from $work"
}

main() {
    local command="${1:-}"
    [ $# -eq 0 ] || shift
    case "$command" in
    check-context) cmd_check_context "$@" ;;
    check-environment) cmd_check_environment "$@" ;;
    sign) cmd_sign "$@" ;;
    notarize) cmd_notarize "$@" ;;
    verify) cmd_verify "$@" ;;
    cleanup) cmd_cleanup "$@" ;;
    *)
        sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//' >&2
        exit 2
        ;;
    esac
}

main "$@"
