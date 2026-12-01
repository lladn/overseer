---
name: overseer
description: Make this Claude Code session the overseer manager for the current repo. Use when the user types /overseer or asks to start overseer here.
---

Run `overseer ctl attach-manager` from the repo root with your Bash tool. This only works inside herdr.

It registers this session as the manager, starts the overseer watcher in the background, and prints your manager instructions. Follow those instructions for the rest of the session.
