Security

- A request with many tool names, allowed tools, tool calls, tool results or leading whitespace in encrypted reasoning no longer holds a CPU core for minutes while it is checked or converted.
- Large upstream content parts and request bodies with many JSON keys are processed in time that grows with their size, not its square.
- A Gemini usage report that grows past 16 KiB now fails the response instead of being repeated with every later usage event.
- A request to Gemini or an Interactions upstream whose tool results would repeat more than 32 MiB of tool names is refused with 400.
