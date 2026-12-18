# Unsigned Windows releases

A browser download may trigger [SmartScreen](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation) with an unknown publisher warning. School policy may prevent students from continuing or block programs in user-writable folders. Test installation and an update on a managed laptop with district IT before rollout. Ask IT to approve the deployment if blocked.

SHA-256 catches damaged downloads. Anyone able to replace both the binaries and checksums on GitHub could still supply a malicious build. Protect release access and use the URL override only with a trusted server.

[Microsoft Artifact Signing](https://azure.microsoft.com/en-us/products/artifact-signing/) (formerly Azure Trusted Signing) lists Basic at US $9.99/month for 5,000 signatures. It requires identity validation. Signing identifies the publisher and can support IT allow rules. It cannot guarantee that SmartScreen or school policy will allow a new build. If adopted, sign both exes before generating checksums.
