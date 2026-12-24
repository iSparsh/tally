#!/usr/bin/env bash
set -u
shopt -s nullglob

minutes=${1:?}
name=${2:?}
units=${3:?}
script=$(realpath -- "$0")
state=$(dirname -- "$script")
records=$state/unfinished

decode() {
    printf -v path '%b' "${1//%/\\x}"
}

expired() {
    [ -n "$(find "$1" -maxdepth 0 -type f -user "$(id -u)" -mmin +"$minutes")" ]
}

ours() {
    [[ $1 == /* && ${1##*/} == .tally* && ! -L $1 && -O $1 ]]
}

clear_record() {
    local record=$1 line uri path stage
    local -A stages=()
    grep -qE '^\{"(Parked|Bound)":' "$record" && return
    while IFS= read -r line; do
        uri=${line#*:\"file://}
        decode "${uri%\"\}}"
        case $line in
            '{"Stage":'*) stages[$path]=open ;;
            '{"Kept":'*) stages[$path]=kept ;;
        esac
    done < <(grep -E '^\{"(Stage|Kept)":"file://[^"]*"\}$' "$record")
    for stage in "${!stages[@]}"; do
        [ -d "${stage%/*}/" ] || return
        [ -e "$stage/replaced" ] && return
    done
    for stage in "${!stages[@]}"; do
        [ "${stages[$stage]}" = open ] && ours "$stage" || continue
        [ -d "$stage" ] && find "$stage" -xdev -type d ! -perm -u+wx -exec chmod u+rwx -- {} +
        rm -rf --one-file-system -- "${stage:?}" || return
    done
    rm -f -- "${record:?}"
}

if [ -d "$records" ]; then
    exec 9<"$records"
    flock 9
    for record in "$records"/*.jsonl; do
        expired "$record" || continue
        exec 8<"$record"
        flock -n 8 && clear_record "$record"
        exec 8<&-
    done
    left=("$records"/*.jsonl)
    [ ${#left[@]} -gt 0 ] && exit 0
fi

systemctl --user disable --now "$name.timer"
systemctl --user clean --what=state "$name.timer"
rm -f -- "${units:?}/${name:?}.timer" "${units:?}/${name:?}.service" "${script:?}"
rmdir -- "$records" "$state" 2>/dev/null
systemctl --user daemon-reload
