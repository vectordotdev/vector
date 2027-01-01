The `native_json` encoding codec now skips the parts of an event that cannot contain deprecated
Protobuf fields when removing them, reducing per-event encoding time by about 20%.

authors: Yubinghan1
