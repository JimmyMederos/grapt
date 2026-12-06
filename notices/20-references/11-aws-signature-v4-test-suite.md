### AWS Signature Version 4 test suite

`crates/grapt-login/tests/fixtures/aws-sigv4/` holds the header-signing cases
of the AWS SigV4 signing test suite, copied unmodified from the
`aws-signing-test-suite/v4` directory published in the `aws-sigv4 1.6.5` crate
(itself taken from `awslabs/aws-c-auth` `v0.9.0`, `tests/aws-signing-test-suite`).
Only `context.json`, `request.txt` and the `header-*` files are kept. The suite is
Apache-2.0; Copyright Amazon.com, Inc. or its affiliates. It is test data only
and is not compiled into or shipped with Grapt. The signer it checks is Grapt's
own implementation.

