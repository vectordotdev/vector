Fixed a bug in the `file` source where a 1-byte short read during gzip header detection could misclassify a valid gzip file as plain text.

authors: lukesteensen
