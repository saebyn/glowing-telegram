# Publishing the CDK library

The library uses an independent npm version. A normal application deployment
does not publish the library. The repository keeps the placeholder version
`0.0.0` so local file dependencies can be built directly.

1. Verify that the npm scope permits public publication. If npm requires an
   initial package before configuring trusted publishing, a scope maintainer
   can bootstrap from a clean merged checkout in `cdk-constructs/` using
   `npm version --no-git-tag-version 0.1.0`, `npm ci`, `npm test`,
   `npm publish --dry-run`, then `npm publish --access public` with an
   authenticated npm CLI and the required second factor. Choose an unused
   version. Do not commit the release-only version.
2. On npm configure GitHub Actions as the package's trusted publisher for
   `saebyn/glowing-telegram` and workflow filename `publish-cdk-constructs.yml`.
   No stored npm token is needed.
3. For a trusted release, dispatch **Publish CDK constructs to npm** on
   `main` with an unused stable version. It sets the version in the runner,
   tests the packed library with a standalone consumer and publishes publicly
   with provenance. Verify with `npm view @saebyn/glowing-telegram-cdk-constructs version`.

Record the compatible image tag or digest separately. Publishing the library
does not publish images, grant cross-account ECR access or deploy infrastructure.
