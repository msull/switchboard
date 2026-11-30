#!/bin/sh
# Lists every spike as `directory<TAB>question<TAB>answer`, read from
# the first two lines of its README. The list is derived rather than kept
# in a shared file, so a branch that adds a spike edits nothing another
# branch also edits. Numbered spikes come first, then the dated ones.
set -eu
cd "$(dirname "$0")/.."
export LC_ALL=C

numbered_note='no Question:/Answer: lines at the top of README.md (see the table in spikes/README.md)'
plain_note='no Question:/Answer: lines at the top of README.md'

# Prints one spike's line. Only lines 1 and 2 are read, so a pasted
# `Question:` further down a README never passes for the header.
show() {
    dir=$1
    note=$2
    name=$(basename "$dir")
    readme=$dir/README.md
    question=
    answer=
    if [ -f "$readme" ]; then
        question=$(sed -n '1s/^Question: //p' "$readme")
        answer=$(sed -n '2s/^Answer: //p' "$readme")
    fi
    if [ -n "$question" ] && [ -n "$answer" ]; then
        printf '%s\t%s\t%s\n' "$name" "$question" "$answer"
    else
        printf '%s\t%s\n' "$name" "$note"
    fi
}

# Two passes: one glob would sort `2026...` between `20-` and `21-`.
for dir in spikes/[0-9][0-9]-*/; do
    [ -d "$dir" ] || continue
    show "${dir%/}" "$numbered_note"
done
for dir in spikes/*/; do
    [ -d "$dir" ] || continue
    case $(basename "$dir") in
        [0-9][0-9]-*) continue ;;
    esac
    show "${dir%/}" "$plain_note"
done
