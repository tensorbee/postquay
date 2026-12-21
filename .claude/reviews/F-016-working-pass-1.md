# F-016 working review, pass 1

Interim review of src/snapshot.rs against f9716b4. The next review covers the integrated client and IPC.

High, src/snapshot.rs lines 18–70 and 113–198. Eight legal 65,536-byte messages in one channel exceed the 512 KiB serialized limit. The entire terminal loses access to every channel on every reconnect. 501 small messages cause the same problem. The byte check also occurs after loading and copying all bodies. Keep the channel list usable and show bounded recent history with explicit truncation indicators or page by stable ID. Limit data before materializing it. Preserve the original journal data. Test with large bodies and more than 500 messages, including an independent quiet channel. Document limits and surface any remaining overflow to the operator distinctly from a lost connection.

Verdict: changes requested
