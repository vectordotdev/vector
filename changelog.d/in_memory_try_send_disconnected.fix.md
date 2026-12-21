Fixed in-memory buffers configured with `when_full: drop_newest` or `when_full: overflow` treating
a closed downstream component as a full buffer. When the downstream consumer closes, all in-memory
buffer modes (`block`, `drop_newest`, and `overflow`) now report an error for unsent events so
sources using end-to-end acknowledgements do not receive false delivery confirmations, and
`drop_newest`/`overflow` stages record unintentional drops instead of counting intentional drops or
writing to an overflow stage.

authors: armleth
