Question: Does every argv element reach the pane's program unchanged when tmux runs the `shell_quote`d command line through its default-shell?
Answer: Not under zsh: a word `shell_quote` leaves bare that starts with `=` is expanded (`=ls` arrives as `/bin/ls`, `=nosuchthing` stops the launch with status 1); quoted words arrive intact under sh, bash and zsh.

# Pane shell and argv

`shell_quote` (`src/adapters/tmux.rs`) leaves a word bare when every
character is alphanumeric or one of `_-./:=@%+,`. tmux runs the joined
line with `default-shell -c`, and the app's tmux config sets no
`default-shell`, so it is the user's `$SHELL`.

## Command

    sh run.sh

Private socket `switchboard-test-pane-shell`, killed on exit. tmux 3.8,
macOS. The script writes the `new-session` line to `source-file -` with
the `tmux_quote` escapes, as the adapter does.

## Output

    /bin/sh | word =ls | status 0 | argv <=ls> 
    /bin/sh | word =nosuchthing | status 0 | argv <=nosuchthing> 
    /bin/sh | word '=ls' | status 0 | argv <=ls> 
    /bin/sh | word 'a b $HOME ; `id` it'\''s' | status 0 | argv <a b $HOME ; `id` it's> 
    /bin/bash | word =ls | status 0 | argv <=ls> 
    /bin/bash | word =nosuchthing | status 0 | argv <=nosuchthing> 
    /bin/bash | word '=ls' | status 0 | argv <=ls> 
    /bin/bash | word 'a b $HOME ; `id` it'\''s' | status 0 | argv <a b $HOME ; `id` it's> 
    /bin/zsh | word =ls | status 0 | argv </bin/ls> 
    /bin/zsh | word =nosuchthing | status 1 | argv (not run) 
    /bin/zsh | word '=ls' | status 0 | argv <=ls> 
    /bin/zsh | word 'a b $HOME ; `id` it'\''s' | status 0 | argv <a b $HOME ; `id` it's> 

## Recommendation

A rendered argument can start with `=` (a title, say). Single-quote a
word that starts with `=` in `shell_quote`, or refuse or alter such a
rendered value.
