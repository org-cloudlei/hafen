#!/bin/bash
# Local dry test of sign-smoke.sh: no Apple account, no real certificate, no network.
#
#   release/signing/test.sh [--binary PATH]
#
# Signs a copy of a small test binary (or PATH, e.g. target/release/hafend) with a throwaway
# self-signed identity in a throwaway keychain, checks every refusal path (context, environment
# protection, missing or broken credentials, Developer ID checks), runs notarize against a stub
# `xcrun`, and checks that no key material or keychain is left behind, that the user keychain
# search list is unchanged and that no secret value ever reaches the output.
#
# Optional real-world check of `verify` against a binary that is Developer ID signed and
# notarized by someone else (read-only, needs network for the online ticket check):
#   HAFEN_SIGN_TEST_REFERENCE=/path/to/binary HAFEN_SIGN_TEST_REFERENCE_TEAM=TEAMID10CH \
#     release/signing/test.sh
#
# macOS only (codesign, security). Leaves nothing behind outside its own temp directory.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
SCRIPT="$HERE/sign-smoke.sh"
ENTITLEMENTS="$ROOT/crates/hafend/entitlements.plist"
IDENTIFIER="dev.hafen.hafend"

[ "$(uname -s)" = "Darwin" ] || {
    echo "test.sh: macOS only" >&2
    exit 2
}

binary=""
while [ $# -gt 0 ]; do
    case "$1" in
    --binary) binary="$2"; shift 2 ;;
    *) echo "test.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done

TMP="$(mktemp -d "${TMPDIR:-/tmp}/hafen-sign-test.XXXXXX")"
TMP="$(cd "$TMP" && pwd -P)"
cleanup() {
    if [ -d "$TMP" ]; then
        # A failed test may leave a keychain behind; it is only ever created under $TMP.
        find "$TMP" -name '*.keychain-db' -exec security delete-keychain {} \; 2>/dev/null || true
        rm -rf "$TMP"
    fi
}
trap cleanup EXIT

# The CI context must not leak into the local run: --test-identity is refused on Actions.
unset GITHUB_ACTIONS GITHUB_EVENT_NAME GITHUB_REF GITHUB_REPOSITORY GITHUB_SHA
unset HAFEN_SIGN_P12_BASE64 HAFEN_SIGN_P12_PASSWORD HAFEN_SIGN_TEAM_ID
unset HAFEN_NOTARY_KEY_BASE64 HAFEN_NOTARY_KEY_ID HAFEN_NOTARY_ISSUER_ID

passed=0
failed=0
SECRETS=()

ok() {
    passed=$((passed + 1))
    printf '  ok    %s\n' "$1"
}
not_ok() {
    failed=$((failed + 1))
    printf '  FAIL  %s\n' "$1"
    [ -z "${2:-}" ] || sed 's/^/        | /' "$2"
}

# Fails the test if any registered secret value appears in the output file.
leaks() {
    local out="$1" secret
    for secret in "${SECRETS[@]+"${SECRETS[@]}"}"; do
        if grep -qF -- "$secret" "$out"; then
            return 0
        fi
    done
    return 1
}

# expect_ok NAME CMD...           command succeeds and leaks nothing
# expect_fail NAME PATTERN CMD... command fails, its output matches PATTERN, leaks nothing
expect_ok() {
    local name="$1" out="$TMP/out.txt"
    shift
    if "$@" >"$out" 2>&1; then
        if leaks "$out"; then not_ok "$name (secret in output)"; else ok "$name"; fi
    else
        not_ok "$name (exit $?)" "$out"
    fi
}
expect_fail() {
    local name="$1" pattern="$2" out="$TMP/out.txt"
    shift 2
    if "$@" >"$out" 2>&1; then
        not_ok "$name (succeeded)" "$out"
    elif ! grep -qE -- "$pattern" "$out"; then
        not_ok "$name (output does not match /$pattern/)" "$out"
    elif leaks "$out"; then
        not_ok "$name (secret in output)" "$out"
    else
        ok "$name"
    fi
}

search_list() { security list-keychains -d user; }
SEARCH_LIST_BEFORE="$(search_list)"

echo "sign-smoke.sh: static checks"
expect_ok "bash -n" bash -n "$SCRIPT"
if command -v shellcheck >/dev/null; then
    expect_ok "shellcheck" shellcheck "$SCRIPT" "$0"
else
    echo "  skip  shellcheck (not installed)"
fi
expect_fail "unknown command prints usage" "check-context" "$SCRIPT" frobnicate

echo "check-context"
ctx() { env GITHUB_EVENT_NAME="$1" GITHUB_REF="$2" GITHUB_REPOSITORY="$3" "$SCRIPT" check-context; }
expect_ok "dispatch of main upstream" ctx workflow_dispatch refs/heads/main org-cloudlei/hafen
expect_fail "push event" "workflow_dispatch" ctx push refs/heads/main org-cloudlei/hafen
expect_fail "pull request" "workflow_dispatch" ctx pull_request refs/pull/1/merge org-cloudlei/hafen
expect_fail "other branch" "refs/heads/main" ctx workflow_dispatch refs/heads/topic org-cloudlei/hafen
expect_fail "tag named main" "refs/heads/main" ctx workflow_dispatch refs/tags/main org-cloudlei/hafen
expect_fail "fork" "runs only in" ctx workflow_dispatch refs/heads/main someone/hafen
expect_fail "commit mismatch" "not the dispatched commit" \
    env GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REF=refs/heads/main \
    GITHUB_REPOSITORY=org-cloudlei/hafen GITHUB_SHA=0000000000000000000000000000000000000000 \
    "$SCRIPT" check-context

echo "check-environment"
fx() { "$SCRIPT" check-environment --fixture "$HERE/fixtures/$1"; }
expect_ok "reviewers + main only" fx protected
if fx protected 2>&1 | grep warning >/dev/null; then
    not_ok "fully protected prints no warning"
else
    ok "fully protected prints no warning"
fi
self_review_out="$(fx self-review 2>&1)"
if grep -q "warning: .*approve it" <<<"$self_review_out"; then
    ok "self-review allowed warns"
else
    not_ok "self-review allowed warns"
fi
if grep -q "warning: .*bypass" <<<"$self_review_out"; then
    ok "administrator bypass warns"
else
    not_ok "administrator bypass warns"
fi
expect_ok "self-review allowed still passes" fx self-review
expect_fail "unprotected" "not protected" fx unprotected
expect_fail "no reviewers" "no required reviewers" fx no-reviewers
expect_fail "all protected branches" "main only" fx protected-branches
expect_fail "extra branch pattern" "expected only branch main" fx extra-branch
expect_fail "tag policy named main" "expected only branch main" fx tag-main

echo "throwaway identity"
# A self-signed code signing certificate, valid for one day, in a PKCS#12 file.
cat >"$TMP/cert.cnf" <<'EOF'
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext
[dn]
CN = Hafen Signing Dry Test
OU = HAFENTEST0
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
EOF
P12_PASSWORD="$(openssl rand -hex 16)"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -config "$TMP/cert.cnf" \
    -keyout "$TMP/key.pem" -out "$TMP/cert.pem" 2>/dev/null
openssl pkcs12 -export -inkey "$TMP/key.pem" -in "$TMP/cert.pem" -out "$TMP/id.p12" \
    -passout "pass:$P12_PASSWORD" 2>/dev/null
P12_BASE64="$(base64 <"$TMP/id.p12" | tr -d '\n')"
rm -f "$TMP/key.pem"
# Everything the signing step gets that must never be printed.
SECRETS=("$P12_PASSWORD" "${P12_BASE64:0:64}" "${P12_BASE64: -64}")
ok "self-signed identity created"

if [ -z "$binary" ]; then
    binary="$TMP/hafend"
    if command -v cc >/dev/null && printf 'int main(void){return 0;}\n' |
        cc -x c -o "$binary" - 2>/dev/null; then
        :
    else
        cp /usr/bin/true "$binary"
    fi
fi
[ -f "$binary" ] || {
    echo "test.sh: $binary not found" >&2
    exit 1
}

signenv() {
    env HAFEN_SIGN_P12_BASE64="$P12_BASE64" HAFEN_SIGN_P12_PASSWORD="$P12_PASSWORD" \
        HAFEN_SIGN_TEAM_ID=HAFENTEST0 "$@"
}
sign() {
    signenv "$SCRIPT" sign --binary "$binary" --entitlements "$ENTITLEMENTS" \
        --identifier "$IDENTIFIER" "$@"
}

echo "sign: refusals"
expect_fail "missing credentials" "missing required environment variable\(s\): HAFEN_SIGN_P12_BASE64 HAFEN_SIGN_P12_PASSWORD HAFEN_SIGN_TEAM_ID" \
    "$SCRIPT" sign --binary "$binary" --entitlements "$ENTITLEMENTS" --identifier "$IDENTIFIER" --work "$TMP/w0"
expect_fail "missing arguments" "needs --binary" signenv "$SCRIPT" sign --work "$TMP/w0"
expect_fail "bad team ID" "ten-character team ID" \
    env HAFEN_SIGN_P12_BASE64="$P12_BASE64" HAFEN_SIGN_P12_PASSWORD="$P12_PASSWORD" \
    HAFEN_SIGN_TEAM_ID=nope "$SCRIPT" sign --binary "$binary" --entitlements "$ENTITLEMENTS" \
    --identifier "$IDENTIFIER" --work "$TMP/w0" --test-identity
expect_fail "invalid base64" "not valid base64|decodes to nothing" \
    env HAFEN_SIGN_P12_BASE64='!!!not base64!!!' HAFEN_SIGN_P12_PASSWORD="$P12_PASSWORD" \
    HAFEN_SIGN_TEAM_ID=HAFENTEST0 "$SCRIPT" sign --binary "$binary" \
    --entitlements "$ENTITLEMENTS" --identifier "$IDENTIFIER" --work "$TMP/w1" --test-identity
expect_fail "wrong certificate password" "cannot import the certificate" \
    env HAFEN_SIGN_P12_BASE64="$P12_BASE64" HAFEN_SIGN_P12_PASSWORD=wrong-password \
    HAFEN_SIGN_TEAM_ID=HAFENTEST0 "$SCRIPT" sign --binary "$binary" \
    --entitlements "$ENTITLEMENTS" --identifier "$IDENTIFIER" --work "$TMP/w2" --test-identity
expect_fail "test identity refused on Actions" "local dry test only" \
    env GITHUB_ACTIONS=true HAFEN_SIGN_P12_BASE64="$P12_BASE64" \
    HAFEN_SIGN_P12_PASSWORD="$P12_PASSWORD" HAFEN_SIGN_TEAM_ID=HAFENTEST0 "$SCRIPT" sign \
    --binary "$binary" --entitlements "$ENTITLEMENTS" --identifier "$IDENTIFIER" \
    --work "$TMP/w3" --test-identity
expect_fail "self-signed is no Developer ID" "exactly one valid Developer ID Application identity" \
    sign --work "$TMP/w4"
for w in w1 w2 w4; do
    if [ -n "$(find "$TMP/$w" \( -name '*.p12' -o -name '*.keychain-db' \) 2>/dev/null)" ]; then
        not_ok "no key material left after a refused sign ($w)"
    else
        ok "no key material left after a refused sign ($w)"
    fi
done

echo "sign: throwaway identity"
WORK="$TMP/work"
expect_ok "sign + verify" sign --work "$WORK" --test-identity
SIGNED="$WORK/out/$(basename "$binary")"
if [ -f "$SIGNED" ]; then
    ok "signed copy in out/"
else
    not_ok "signed copy in out/"
fi
if cmp -s "$binary" "$SIGNED"; then
    not_ok "input binary left unchanged (copy differs)"
else
    ok "input binary left unchanged (copy differs)"
fi
if [ -z "$(find "$WORK" \( -name '*.p12' -o -name '*.p8' -o -name '*.keychain-db' \))" ]; then
    ok "keychain and certificate removed"
else
    not_ok "keychain and certificate removed"
fi
if [ "$(search_list)" = "$SEARCH_LIST_BEFORE" ]; then
    ok "keychain search list unchanged"
else
    not_ok "keychain search list unchanged"
fi
details="$(codesign --display --verbose=4 "$SIGNED" 2>&1)"
if grep -q "^Authority=Hafen Signing Dry Test$" <<<"$details"; then
    ok "signed by the test identity"
else
    not_ok "signed by the test identity"
fi
if grep -qxF "Identifier=$IDENTIFIER" <<<"$details"; then
    ok "identifier $IDENTIFIER"
else
    not_ok "identifier $IDENTIFIER"
fi

echo "verify"
vfy() { "$SCRIPT" verify "$@"; }
expect_ok "test identity, entitlements, identifier" \
    vfy --binary "$SIGNED" --test-identity --entitlements "$ENTITLEMENTS" --identifier "$IDENTIFIER"
expect_fail "Developer ID required" "not signed by a Developer ID Application certificate" \
    vfy --binary "$SIGNED" --team-id HAFENTEST0
expect_fail "needs a team" "needs --team-id" vfy --binary "$SIGNED"
expect_fail "test identity refused on Actions" "local dry test only" \
    env GITHUB_ACTIONS=true "$SCRIPT" verify --binary "$SIGNED" --test-identity
expect_fail "test identity cannot claim notarization" "cannot be combined" \
    vfy --binary "$SIGNED" --test-identity --notarized
expect_fail "wrong identifier" "identifier is not" \
    vfy --binary "$SIGNED" --test-identity --identifier dev.hafen.other
printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' \
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">' \
    '<plist version="1.0"><dict><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>' \
    >"$TMP/other.plist"
expect_fail "entitlements differ" "entitlements differ" \
    vfy --binary "$SIGNED" --test-identity --entitlements "$TMP/other.plist"
cp "$SIGNED" "$TMP/tampered"
printf 'x' >>"$TMP/tampered"
expect_fail "tampered binary" "does not verify" vfy --binary "$TMP/tampered" --test-identity
cp "$binary" "$TMP/adhoc"
codesign --force --sign - --options runtime "$TMP/adhoc" 2>/dev/null
expect_fail "ad-hoc signature" "ad-hoc signature" vfy --binary "$TMP/adhoc" --test-identity
cp "$binary" "$TMP/noruntime"
codesign --force --sign - "$TMP/noruntime" 2>/dev/null
expect_fail "no hardened runtime" "hardened runtime" vfy --binary "$TMP/noruntime" --test-identity

echo "notarize (stub xcrun)"
# A fake `xcrun notarytool` that records its arguments and the key file's mode and answers like
# the notary service. NOTARY_STUB_STATUS picks the answer.
mkdir -p "$TMP/stub"
cat >"$TMP/stub/xcrun" <<'EOF'
#!/bin/bash
set -euo pipefail
[ "$1" = notarytool ] || exit 64
shift
sub="$1"
shift
key=""
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
    [ "${args[$i]}" != --key ] || key="${args[$((i + 1))]}"
done
{
    echo "$sub $*"
    echo "key-mode $(stat -f %Lp "$key")"
    echo "key-pem $(head -n 1 "$key")"
} >>"$NOTARY_STUB_LOG"
case "$sub" in
submit)
    echo "Conducting pre-submission checks..." >&2
    printf '{"id":"2efe2717-52ef-43a5-96dc-0797e4ca1041","status":"%s","message":"Processing complete"}\n' \
        "$NOTARY_STUB_STATUS"
    [ "$NOTARY_STUB_STATUS" = Accepted ]
    ;;
log)
    out="${args[$((${#args[@]} - 1))]}"
    printf '{"status":"%s","statusSummary":"stub","issues":null}\n' "$NOTARY_STUB_STATUS" >"$out"
    ;;
*) exit 64 ;;
esac
EOF
chmod +x "$TMP/stub/xcrun"
NOTARY_KEY_BASE64="$(printf '%s\n%s\n%s\n' '-----BEGIN PRIVATE KEY-----' \
    "$(openssl rand -base64 48)" '-----END PRIVATE KEY-----' | base64 | tr -d '\n')"
SECRETS+=("${NOTARY_KEY_BASE64:0:64}" "${NOTARY_KEY_BASE64: -48}")
notarize() {
    env PATH="$TMP/stub:$PATH" NOTARY_STUB_LOG="$TMP/notary.log" NOTARY_STUB_STATUS="$1" \
        HAFEN_NOTARY_KEY_BASE64="$NOTARY_KEY_BASE64" HAFEN_NOTARY_KEY_ID=ABCDE12345 \
        HAFEN_NOTARY_ISSUER_ID=69a6de7e-0000-47e3-e053-5b8c7c11a4d1 \
        "$SCRIPT" notarize --work "$WORK"
}
: >"$TMP/notary.log"
expect_ok "accepted" notarize Accepted
submitted="^submit $WORK/out/$(basename "$binary").zip --key $WORK/secrets/notary-key.p8"
submitted="$submitted --key-id ABCDE12345 "
if grep -q "$submitted" "$TMP/notary.log"; then
    ok "submits the zip with the API key"
else
    not_ok "submits the zip with the API key" "$TMP/notary.log"
fi
if grep -q -- "--wait --timeout 45m --output-format json" "$TMP/notary.log"; then
    ok "waits for the result as JSON"
else
    not_ok "waits for the result as JSON" "$TMP/notary.log"
fi
if grep -qx "key-mode 600" "$TMP/notary.log"; then
    ok "key file is 0600"
else
    not_ok "key file is 0600" "$TMP/notary.log"
fi
if grep -qx "key-pem -----BEGIN PRIVATE KEY-----" "$TMP/notary.log"; then
    ok "key file decoded"
else
    not_ok "key file decoded" "$TMP/notary.log"
fi
if [ ! -e "$WORK/secrets/notary-key.p8" ]; then
    ok "key removed after notarize"
else
    not_ok "key removed after notarize"
fi
if [ -s "$WORK/out/notary-log.json" ] && [ -s "$WORK/out/SHA256SUMS" ]; then
    ok "notary log and checksums kept"
else
    not_ok "notary log and checksums kept"
fi
if [ "$(unzip -Z1 "$WORK/out/$(basename "$binary").zip")" = "$(basename "$binary")" ]; then
    ok "zip holds the binary"
else
    not_ok "zip holds the binary"
fi
expect_fail "invalid" "ended with status Invalid" notarize Invalid
if [ ! -e "$WORK/secrets/notary-key.p8" ]; then
    ok "key removed after a rejection"
else
    not_ok "key removed after a rejection"
fi
expect_fail "bad key ID" "key ID" env HAFEN_NOTARY_KEY_BASE64="$NOTARY_KEY_BASE64" \
    HAFEN_NOTARY_KEY_ID=short HAFEN_NOTARY_ISSUER_ID=69a6de7e-0000-47e3-e053-5b8c7c11a4d1 \
    "$SCRIPT" notarize --work "$WORK"
expect_fail "not a .p8 key" "not an App Store Connect API key" \
    env PATH="$TMP/stub:$PATH" HAFEN_NOTARY_KEY_BASE64="$P12_BASE64" HAFEN_NOTARY_KEY_ID=ABCDE12345 \
    HAFEN_NOTARY_ISSUER_ID=69a6de7e-0000-47e3-e053-5b8c7c11a4d1 "$SCRIPT" notarize --work "$WORK"
expect_fail "nothing signed" "run sign first" \
    env HAFEN_NOTARY_KEY_BASE64="$NOTARY_KEY_BASE64" HAFEN_NOTARY_KEY_ID=ABCDE12345 \
    HAFEN_NOTARY_ISSUER_ID=69a6de7e-0000-47e3-e053-5b8c7c11a4d1 \
    "$SCRIPT" notarize --work "$TMP/empty"

echo "cleanup"
mkdir -p "$WORK/secrets"
printf 'leftover' >"$WORK/secrets/identity.p12"
expect_ok "removes leftovers" "$SCRIPT" cleanup --work "$WORK"
if [ ! -e "$WORK/secrets" ] && [ -s "$WORK/out/notary-log.json" ]; then
    ok "secrets gone, reports kept"
else
    not_ok "secrets gone, reports kept"
fi
expect_ok "nothing to clean" "$SCRIPT" cleanup --work "$WORK"

if [ -n "${HAFEN_SIGN_TEST_REFERENCE:-}" ]; then
    echo "verify: reference binary (Developer ID, notarized)"
    expect_ok "Developer ID + team + timestamp + notarization" \
        vfy --binary "$HAFEN_SIGN_TEST_REFERENCE" --team-id "${HAFEN_SIGN_TEST_REFERENCE_TEAM:?}" --notarized
    expect_fail "wrong team" "team" \
        vfy --binary "$HAFEN_SIGN_TEST_REFERENCE" --team-id ZZZZZZZZZZ
else
    echo "  skip  reference binary (set HAFEN_SIGN_TEST_REFERENCE and HAFEN_SIGN_TEST_REFERENCE_TEAM)"
fi

if [ "$(search_list)" = "$SEARCH_LIST_BEFORE" ]; then
    ok "keychain search list unchanged at the end"
else
    not_ok "keychain search list unchanged at the end"
fi

echo
echo "$passed passed, $failed failed"
[ "$failed" -eq 0 ]
