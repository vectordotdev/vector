The GELF decoder now decompresses gzip/zlib-compressed frames on stream transports instead of failing JSON parsing and dropping them, mirroring datagram transports. A new `gelf.decompression` decoding option controls this (`Auto` by default, `None` to reject compressed frames); datagram inputs keep using `framing.chunked_gelf.decompression` on its own. With the default NUL-delimited stream framing, only compressed frames without NUL bytes arrive intact — use length-delimited framing otherwise.

authors: yackushevas
