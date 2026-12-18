# Shell integration for flocate (zsh)
# Add to ~/.zshrc:
#   source /path/to/flocate.zsh

# Jump to selected directory (or parent directory if a file is chosen)
fcd() {
    local target
    target="$(flocate -i -t dir "$@")" || return
    if [[ -d "$target" ]]; then
        builtin cd -- "$target"
    elif [[ -e "$target" ]]; then
        builtin cd -- "${target:h}"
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
    [[ -n "$target" ]] && xdg-open "$target" >/dev/null 2>&1 &|
}

# ZLE widget to insert selected path onto the command line (Optional keybinding: Alt+F)
flocate-insert-widget() {
    local selected
    selected="$(flocate -i)"
    if [[ -n "$selected" ]]; then
        LBUFFER+="${(q)selected}"
    fi
    zle reset-prompt
}
zle -N flocate-insert-widget

# Uncomment to bind Alt+F:
# bindkey '\ef' flocate-insert-widget
