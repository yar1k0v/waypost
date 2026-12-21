#!/bin/sh
# Downloads and unpacks the data of one source. Called by waypost-builder prepare.
#
# fetch.sh get <file>
#   Downloads the address in URL into <file>. With ETAG or LAST_MODIFIED set it
#   asks only for something newer: "code 304" means there is nothing newer, and
#   <file> is of no use. Prints three lines for each try: code, etag, last-modified.
# fetch.sh unpack <archive> <name> <file>
#   Writes the one data file of <archive> into <file>. The ending of <name>
#   says what it is: .7z, .zip or .gz.
#
# The address can hold a token: nothing here prints it.
# Exit code: 0, or the one of curl, 7z or gzip.
set -eu

get() {
    out=$1
    # curl repeats a timeout and an answer such as 503 by itself. Without -g it
    # reads [ ] { } in an address as a pattern, and prints the address in its error.
    set -- -gfsSL --retry 3 -o "$out" \
        -w 'code %{http_code}\netag %header{etag}\nlast-modified %header{last-modified}\n'
    if [ -n "${ETAG:-}" ]; then
        set -- "$@" -H "If-None-Match: $ETAG"
    elif [ -n "${LAST_MODIFIED:-}" ]; then
        set -- "$@" -H "If-Modified-Since: $LAST_MODIFIED"
    fi
    wait=2
    while :; do
        code=0
        curl "$@" "$URL" || code=$?
        case $code in
            # No connection, or it broke. An answer such as 404 (22) is final.
            5 | 6 | 7 | 18 | 28 | 35 | 52 | 56 | 92) ;;
            *) return "$code" ;;
        esac
        [ "$wait" -le 16 ] || return "$code"
        echo "no connection (curl exit code $code), next try in $wait s" >&2
        sleep "$wait"
        wait=$((wait * 2))
    done
}

unpack() {
    case $2 in
        *.7z) 7z x -so "$1" > "$3" ;;
        # The archives of GeoNames also hold a readme.txt.
        *.zip) 7z x -so "$1" '-x!readme.txt' > "$3" ;;
        *.gz) gzip -dc < "$1" > "$3" ;;
        *)
            echo "fetch.sh cannot unpack this file" >&2
            return 2
            ;;
    esac
}

case ${1:-} in
    get) get "$2" ;;
    unpack) unpack "$2" "$3" "$4" ;;
    *)
        sed -n '2,/^set /s/^# \{0,1\}//p' "$0" >&2
        exit 2
        ;;
esac
