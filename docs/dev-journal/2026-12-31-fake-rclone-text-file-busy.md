# Flaky tests: "Text file busy" when running the fake rclone

## Symptom

`backend_etag` and `backend_stall` tests failed at random in CI with
`failed to spawn rclone: Text file busy (os error 26)`. A rerun usually
passed. Locally, looping `backend_etag` under load failed 831 of 2,000 runs.

## Root cause

Each test wrote its fake `rclone` script with `std::fs::write` and then ran
it. Tests in one binary run on parallel threads. If another thread forked
while the script was open for writing, the forked child inherited that
descriptor and held it until its own `exec`. Linux refuses to execute a file
that anyone has open for writing (ETXTBSY), even though the writing thread had
already closed it.

## Fix

`tests/common/mod.rs::write_fake_rclone` writes the script through a child
`sh`, so the test process never holds a writable descriptor that could leak.
The same loop then passed 4,000 of 4,000 runs.

## Follow-up

Use that helper for any new test that creates an executable and runs it. The
daemon is unaffected: it never writes the `rclone` binary it runs.
