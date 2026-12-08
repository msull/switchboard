Added: `dispatch close --allow-untracked` closes a ticket whose only changes are untracked files, copying them under the ticket's directory first; close and restart refusals now list files by tree with their status.
Fixed: Removing a ticket's tree no longer deletes untracked files when git is set to `status.showUntrackedFiles=no`.
