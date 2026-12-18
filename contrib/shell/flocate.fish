# Shell integration for flocate (fish)
# Add to ~/.config/fish/config.fish:
#   source /path/to/flocate.fish

# Jump to selected directory (or parent directory if a file is chosen)
function fcd --description "Jump to directory via flocate TUI"
    set -l target (flocate -i -t dir $argv)
    or return $status
    if test -d "$target"
        cd -- "$target"
    else if test -e "$target"
        cd -- (path dirname -- "$target")
    end
end

# Open selected file in $EDITOR
function fe --description "Open file in EDITOR via flocate TUI"
    set -l target (flocate -i $argv)
    or return $status
    set -l editor (set -q EDITOR; and echo $EDITOR; or echo vi)
    if test -n "$target"
        $editor -- "$target"
    end
end

# Open selected file/directory with xdg-open
function fo --description "Open file/directory with xdg-open via flocate TUI"
    set -l target (flocate -i $argv)
    or return $status
    if test -n "$target"
        xdg-open "$target" >/dev/null 2>&1 &
    end
end

# Insert selected path onto the command line (Optional keybinding: Alt+F)
function __flocate_insert_path
    set -l selected (flocate -i)
    if test -n "$selected"
        commandline -i -- (string escape -- "$selected")
    end
    commandline -f repaint
end

# Uncomment to bind Alt+F:
# bind \ef __flocate_insert_path
