#!/bin/bash
# Usage: check-elves.sh DIR. Fails when an ELF file under DIR needs a library the host lacks.
set -uo pipefail
bad=0
while IFS= read -r -d '' f; do
	[[ $(head -c 4 "$f" | od -An -c | tr -d ' ') == '177ELF' ]] || continue
	missing=$(ldd "$f" 2>&1 | grep -E 'not found|version .* not found' || true)
	if [[ -n $missing ]]; then
		bad=$((bad + 1))
		printf '%s:\n%s\n' "${f#$1/}" "$missing"
	fi
done < <(find "$1" -type f ! -type l -print0)
echo "check-elves: $bad files with missing libraries"
exit $((bad > 0))
