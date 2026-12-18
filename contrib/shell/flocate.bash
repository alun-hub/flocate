# Shell integration for flocate (bash)
# Add to ~/.bashrc:
#   source /path/to/flocate.bash

# Jump to selected directory (or parent directory if a file is chosen)
fcd() {
    local target
    target="$(flocate -i -t dir "$@")" || return
    if [[ -d "$target" ]]; then
        builtin cd -- "$target"
    elif [[ -e "$target" ]]; then
        builtin cd -- "$(dirname -- "$target")"
    fi
}

# Open selected file in $EDITOR
fe() {
    local target
    target="$(flocate -i "$@")" || return
    [[ -n "$target" ]] && "${EDITOR:-vi}" -- "$target"
}

# Open selected file/directory with xdg-open
fo() {
    local target
    target="$(flocate -i "$@")" || return
    [[ -n "$target" ]] && xdg-open "$target" >/dev/null 2>&1 &
}

# Insert selected path onto the command line (Optional keybinding: Alt+F)
__flocate_insert_path() {
    local selected quoted
    selected="$(flocate -i)" || return
    printf -v quoted '%q' "$selected"
    READLINE_LINE="${READLINE_LINE:0:$READLINE_POINT}${quoted}${READLINE_LINE:$READLINE_POINT}"
    READLINE_POINT=$((READLINE_POINT + ${#quoted}))
}

# Uncomment to bind Alt+F to insert a path:
# bind -x '"\ef": __flocate_insert_path'
