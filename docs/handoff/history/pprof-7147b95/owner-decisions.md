# 9.6 / O5: pprof migration contract

2026-11-29, owner responses to the three pre-implementation questions:

- Exposure: 「仅本机回环 (Recommended)」. Off by default. The separate debug listener accepts verified loopback bindings only; no wildcard or remote access, and no change to the main listener.
- `/debug/pprof/cmdline`: 「移除并返回 404 (Recommended)」. Omit the route from the index, return 404 to direct requests and do not read process arguments.
- Disable/address change: 「停止可取消采样 (Recommended)」. Stop accepting and cancel interruptible work. Track already running noninterruptible native work until it exits safely; a timeout or dropping a join handle is not proof it stopped.

These decisions resolve the alternatives in `plan.md` and deliberately narrow baseline behavior. No exception was granted to secret handling, dependency notices, review, signing or release gates. Carry the dated owner rulings into the lane's `docs/OPEN-QUESTIONS.md` when implementation starts. This is not independent approval of the High-risk plan.
