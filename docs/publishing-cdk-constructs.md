# Publishing the CDK library

Publishing a stable GitHub release runs the CDK job in
[`publish_ts_types.yml`](../.github/workflows/publish_ts_types.yml). The types
and CDK jobs run independently. Each decides whether its own package changed.
The CDK job has read-only repository access and uses npm trusted publishing
with provenance.

## One-time npm setup

1. Confirm public publishing access to the `@saebyn` scope. Configure a
   GitHub Actions trusted publisher **for the constructs package**,
   `@saebyn/glowing-telegram-cdk-constructs`, using owner `saebyn`, repository
   `glowing-telegram` and workflow filename `publish_ts_types.yml`. The types
   package has its own npm configuration.
2. If npm requires an existing package before enabling trusted publishing,
   a scope maintainer can publish the first version from a clean checkout of
   the intended release tag. Use the tag's stable version without the leading
   `v` and an authenticated npm CLI with the required second factor. From
   `cdk-constructs/`, run the following commands, replacing the example
   version with the actual release version.

   ```sh
   npm ci
   npm version --no-git-tag-version 0.16.0
   npm test
   npm publish --dry-run --access public
   npm publish --access public
   ```

   Finish configuring the trusted publisher. A rerun of the CDK job skips
   a version already on npm. Keep the version changes out of git.

## Release behavior

- A stable tag such as `0.16.0` or `v0.16.0` yields npm version `0.16.0`.
  The repository keeps `0.0.0` for local builds. GitHub prereleases,
  non-stable tags, published versions and releases older than npm's
  `latest` are skipped.
- The job tests a standalone consumer, packs the library and compares the
  files against the latest npm tarball. Only the package version is ignored.
  Compiled code, declarations, documentation and package metadata including
  peer dependency changes all count. An unchanged release leaves the previous
  npm version in place.
- Verify the resulting version with
  `npm view @saebyn/glowing-telegram-cdk-constructs version`. The image
  build runs separately and uses the original GitHub tag. Consumers must
  supply compatible image tags or digests and have repository access.
