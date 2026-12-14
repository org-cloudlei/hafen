#!/bin/sh
# Usage: check-config.sh <fragments.config> <.config>
#
# Fails if an option set in the fragments did not end up in the resolved .config with the same
# value. Kconfig drops requested options whose dependencies are not met without an error; this
# turns that into a build failure, so a fragment never silently means nothing.
set -eu

fragments="$1"
config="$2"
missing=0

while IFS= read -r line; do
    case "$line" in
        CONFIG_*=*)
            if ! grep -qxF "$line" "$config"; then
                actual="$(grep -E "^(# )?${line%%=*}[= ]" "$config" || echo "${line%%=*} not present")"
                echo "config: wanted $line, got: $actual" >&2
                missing=$((missing + 1))
            fi
            ;;
        "# CONFIG_"*" is not set")
            option="${line#\# }"
            option="${option%% *}"
            if grep -qE "^$option=" "$config"; then
                echo "config: wanted $option off, got: $(grep -E "^$option=" "$config")" >&2
                missing=$((missing + 1))
            fi
            ;;
    esac
done < "$fragments"

if [ "$missing" -ne 0 ]; then
    echo "error: $missing option(s) from config/*.config were not applied (unmet dependencies?)" >&2
    exit 1
fi
echo "==> config: all fragment options applied"
