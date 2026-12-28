Archives with made-up data, one for each profile, one with a password, one with recovery data, and
one with copies and details of files. The tests `format_stays_the_same`,
`encrypted_format_stays_the_same`, `recovery_format_stays_the_same` and
`details_format_stays_the_same` in `tests/archive.rs` make them, and check that they can still be
read.

`older` has the same archives in the versions 1 and 2 of the format, which can still be read, but no
longer made.
