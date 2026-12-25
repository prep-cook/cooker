Fixed

- Claude requests now keep consecutive system and developer instructions in order and accept Claude Code’s mid-conversation system turn. The gateway omits unsupported Responses hints and translates reasoning effort to a thinking budget on models such as Claude Sonnet 4.5.
- Claude now uses the upstream model’s thinking settings even when the client names an alias. In translated requests, tool results come before intervening reminders in the same user turn. Native Messages requests keep the system turn in place.
