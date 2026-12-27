# Slash commands

For an overview of Codex CLI slash commands, see [this documentation](https://developers.openai.com/codex/cli/slash-commands).

Use `/provider` in an existing chat and select **Use … for this chat** to continue
the same conversation with another configured provider. Codex selects a suitable
destination model and resets provider-specific model settings. Your chat ID,
readable conversation, tools, and permissions are kept. Private reasoning is
cleared. Wait for the current turn to finish before switching.

The choice is saved for this chat, including after reload or restart. In the same
picker, Space on a provider's details row changes the default for new chats.
