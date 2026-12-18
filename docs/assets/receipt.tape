# dreamd 1.7 demo (DMD-16): "Ask it something from three months ago. Then
# ask for the receipt." Every command and every line of output on screen is
# live dreamd.
#
# Hidden setup (not shown): scripts/demo/receipt-demo.sh --setup-only builds a
# throwaway project at /tmp/dreamd-receipt-demo/my-api with HOME inside that
# folder. Its capture store holds the output of `docker compose ps` from a
# Claude Code session, stored by `dreamd capture` and then dated 90 days back
# (dreamd stamps captures with the current time and has no test clock; only
# the record's date is moved, the captured bytes are untouched), plus three
# captures from today. The hidden lines also bind Ctrl+T to insert the hit's
# blob path, the way you would paste it from the sources line.
#
# Render from the repo root with dreamd on PATH, without uploading:
#   env -u VHS_PUBLISH vhs docs/assets/receipt.tape
# Needs vhs, ttyd, git and jq. The same scene, with its checks, runs headless
# as `bash scripts/demo/receipt-demo.sh`.
Output "docs/assets/receipt.gif"
Set Shell "bash"
Set FontSize 15
Set Width 1720
Set Height 560
Set Padding 24
Set Theme "Catppuccin Mocha"
Set TypingSpeed 28ms
Set PlaybackSpeed 1.5

Hide
Type "rm -rf /tmp/dreamd-receipt-demo && cd $(bash scripts/demo/receipt-demo.sh --setup-only /tmp/dreamd-receipt-demo) && export HOME=/tmp/dreamd-receipt-demo/home DREAMD_LOG=warn" Enter
Type `export PS1='\[\e[1;35m\]my-api\[\e[0m\] $ '` Enter
Type `B=$(dreamd recall --exact "staging postgres port" -k 1 | sed -n 's/^\[#1\] .* blob \([0-9a-f]\{2\}\)\([0-9a-f]*\):.*/.agent\/captures\/blobs\/sha256\/\1\/\2/p') && bind "\"\C-t\": \"$B\""` Enter
Wait+Line@60s /my-api \$\s*$/
Type "clear" Enter
Sleep 500ms
Show

Type "# 90 days ago an agent brought staging up. What port is staging Postgres on?" Enter
Sleep 400ms
Type `dreamd recall --exact "staging postgres port" -k 2` Enter
Wait+Line /my-api \$\s*$/
Sleep 4s

Type "# Then ask for the receipt: re-read the span it names, and hash the blob." Enter
Sleep 400ms
Type "sed -n 1,9p "
Ctrl+T
Sleep 300ms
Enter
Wait+Line /my-api \$\s*$/
Sleep 2s
Type "sha256sum "
Ctrl+T
Sleep 300ms
Enter
Wait+Line /my-api \$\s*$/
Sleep 5s

Hide
Type "cd / && rm -rf /tmp/dreamd-receipt-demo; clear" Enter
Sleep 1s
