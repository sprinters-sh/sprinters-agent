# sprinters-agent
Runs on the VM of a [Sprinters](https://sprinters.sh) job, next to GitHub's runner, and answers the clients of GitHub's
caches in place of GitHub: it keeps the caches in an S3 bucket in your own AWS account. This works with everything that uses
version 2 of GitHub's cache service, such as `actions/cache`, Docker's `type=gha` cache and sccache. Everything else, such as
artifacts, it passes on to GitHub.

## Security
A job runs code of many authors, so the agent holds as little as possible, and the job can't get more than it may have anyway:

- **Which caches a job may use** follows from the token GitHub signs for each job. The console of Sprinters gives the agent
  temporary credentials for exactly these caches, and AWS enforces them. Pull requests from forks can't write any.
- **The token itself never leaves the VM.** The console only gets its content, without the signature, and a proof that GitHub
  signed it ([proof.rs](src/proof.rs)). With the token, the console could act as the job. With the proof, it can't.
- **Caches go straight from the VM to your bucket and back,** never through Sprinters.

## Building
Only Docker is needed:

```bash
./build.sh                      # formats, checks and tests the code
./tests/clients.sh              # tries the agent with real clients and a local S3 server
./build.sh release "$PWD/build" # builds the binaries for x64 and arm64
```

## License
[MIT](LICENSE)

Copyright (c) 2026 InfrastructureX GmbH
