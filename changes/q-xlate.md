Fixed

- Antigravity Chat streams keep distinct indices for parallel tool calls. Streamed and buffered replies report token limits and content filtering with standard Chat finish reasons.
- Antigravity forwards stop sequences from Chat and Messages requests and treats null Responses settings as unset without discarding explicit zero values.
- Antigravity Responses replies report content filtering as incomplete and malformed function calls as failed, retaining partial output and reported usage.
- Simplified translation helpers and removed redundant request copies and tool schema rendering.
