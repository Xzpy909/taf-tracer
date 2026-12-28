Archives with made-up data, one for each profile, one with a password, one with recovery data, one
with copies and details of files, and one with JPEG pictures. The tests `format_stays_the_same`,
`encrypted_format_stays_the_same`, `recovery_format_stays_the_same`,
`details_format_stays_the_same` and `jpeg_format_stays_the_same` in `tests/archive.rs` make them,
and check that they can still be read.

`version3` has the same archives in the versions 3 and 4 of the format, and `older` in the versions
1 and 2. They can still be read, but no longer made.

`pictures` has a drawing made by a program, saved in three ways with `cjpeg`.
