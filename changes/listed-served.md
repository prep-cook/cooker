Fixed

- Browser sign-in callbacks use the running listener’s port after changes to server settings. Forwarded callbacks prefer IPv4 loopback for wildcard binds that accept it.
- Gemini model names include forced prefixes, and the catalog advertises token counting only for models with an account that supports it.
- Codex sign-ins use the configured image base model and reject requests for more than one image (`n > 1`). The Images API accepts registered image aliases, and free Codex accounts no longer list image models.
- An empty account exclusion list overrides provider exclusions.
- Claude version errors retain the documented `claude_code_version_too_old` code.
