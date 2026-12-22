#!/bin/zsh -i
# Terminal supplies the TTY and loads interactive preferences (including EDITOR).
# Both values are data, never evaluated shell source.
emulate -L zsh
dir=${0:A:h}
[[ ${dir:t} == aerogrid-editor-* && ${0:t} == Open.command ]] || exit 1
IFS= read -r -d '' config < "$dir/path" || exit 1
IFS= read -r -d '' preferred < "$dir/editor" || exit 1
/bin/rm -f -- "$dir/path" "$dir/editor" "$dir/Open.command"
/bin/rmdir -- "$dir"
preferred=${preferred:-${EDITOR:-/usr/bin/vi}}
if [[ -x "$preferred" && ! -d "$preferred" ]]; then
    exec "$preferred" "$config"
fi
editor_args=( "${(@Q)${(z)preferred}}" )
exec "${editor_args[@]}" "$config"
