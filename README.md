# CLANKER CAGE

![An example of an agent without clanker cage](/docs/assets/clanker.png)


Container image to hold an agent. 

This repo is just a docker image that in which I want to run agents. The reason I want this is to be able to control agent access to other things on my laptop. For now this is specialised around `Claude` because thats what I have a subscription for but the idea would be to generalise this somewhat as time goes by.


## Overview 

The idea is something like this 

```
┌─────────────────────────────────────────────────────────────────────────────────┐
│                              HOST MACHINE                                       │
│                                                                                 │
│  ┌────────────────────┐    ┌────────────────────┐    ┌────────────────────┐     │
│  │     Neovim         │    │     Terminal       │    │   User Service     │     │
│  │  clanker.nvim      │    │                    │    │  (LaunchAgent /    │     │
│  │  plugin            │    │  $ clanker         │    │   systemd unit)    │     │
│  └─────────┬──────────┘    └─────────┬──────────┘    └─────────┬──────────┘     │
│            │                         │                         │                │
│            │ docker exec             │ docker run              │ manages        │
│            │ (reads pointer file)    │ (builds image,          │                │
│            │                         │  mounts project,        │                │
│            │                         │  sets env, launches)    │                │
│            │                         │                         │                │
│            │                         ▼                         ▼                │
│            │                ┌─────────────────────────────────────────────┐     │
│            │                │           Provider Proxy (Rust)             │     │
│            │                │                                             │     │
│            │                │   Linux: Unix socket                        │     │
│            │                │     ~/.cache/clanker/provider.sock          │     │
│            │                │                                             │     │
│            │                │   macOS: TCP 0.0.0.0:11434                  │     │
│            │                │                                             │     │
│            │                │   Holds DEEPSEEK_API_KEY                    │     │
│            │                │   /health endpoint                          │     │
│            │                └──────────────────────┬──────────────────────┘     │
│            │                                       │                            │
│            │                        API calls (streaming)                       │
│            │                                       │                            │
└────────────┼───────────────────────────────────────┼────────────────────────────┘
             │                                       │
             │                                       ▼
             │                          ┌─────────────────────────┐
             │                          │      DeepSeek API       │
             │                          │  api.deepseek.com/v1    │
             │                          └─────────────────────────┘
             │
             │  (docker exec -i <container> agent-loop ...)
             │
┌────────────▼─────────────────────────────────────────────────────────────────────┐
│                          CONTAINER (clanker:latest)                              │
│                                                                                  │
│  ┌─────────────────────────────────────────────────────────────────────────┐     │
│  │                              /workspace                                 │     │
│  │                       (project mounted read-write)                      │     │
│  └─────────────────────────────────────────────────────────────────────────┘     │
│                                                                                  │
│  ┌─────────────────────────────────────────────────────────────────────────┐     │
│  │                           agent-loop.py                                 │     │
│  │                                                                         │     │
│  │   ┌──────────────┐    ┌──────────────┐    ┌──────────────────┐          │     │
│  │   │  Construct   │───▶│  Call LLM    │───▶│  Parse Response  │          │     │
│  │   │  Messages    │    │  (streaming) │    │                  │          │     │
│  │   └──────────────┘    └──────┬───────┘    └────────┬─────────┘          │     │
│  │                              │                     │                    │     │
│  │                              │                     │ Tool calls?        │     │
│  │                              │                     ▼                    │     │
│  │   ┌──────────────┐    ┌──────▼───────┐    ┌──────────────────┐          │     │
│  │   │  Execute Tool│◀───┤  Tool Loop   │    │  Final Answer    │          │     │
│  │   │  (read_file, │    │              │    │  (text response) │          │     │
│  │   │   run_shell, │    └──────────────┘    └──────────────────┘          │     │
│  │   │   search,    │                                                      │     │
│  │   │   list)      │                                                      │     │
│  │   └──────────────┘                                                      │     │
│  └─────────────────────────────────────────────────────────────────────────┘     │
│                                                                                  │
│  ┌─────────────────────────────────────────────────────────────────────────┐     │
│  │                        Provider Connection                              │     │
│  │                                                                         │     │
│  │   Linux: /var/run/provider.sock (mounted from host)                     │     │
│  │   macOS: http://host.docker.internal:11434 (TCP)                        │     │
│  │                                                                         │     │
│  │   Mode set by CLANKER_PROVIDER_MODE env var                             │     │
│  └─────────────────────────────────────────────────────────────────────────┘     │
│                                                                                  │
│  ┌─────────────────────────────────────────────────────────────────────────┐     │
│  │                     Skills & Configuration                              │     │
│  │                                                                         │     │
│  │   /etc/clanker/skills/SKILL.md          (global, from image)            │     │
│  │   /workspace/.clanker/skills/SKILL.md   (project-specific, if exists)   │     │
│  │   /workspace/.clanker/config            (project config)                │     │
│  └─────────────────────────────────────────────────────────────────────────┘     │
│                                                                                  │
│  ┌─────────────────────────────────────────────────────────────────────────┐     │
│  │                          User & Permissions                             │     │
│  │                                                                         │     │
│  │   entrypoint.sh: adapts UID/GID to match host                           │     │
│  │   gosu: drops privileges to clanker user                                │     │
│  │   /run/secrets/provider.key: mounted tmpfs (if direct API mode)         │     │
│  └─────────────────────────────────────────────────────────────────────────┘     │
│                                                                                  │
└──────────────────────────────────────────────────────────────────────────────────┘
```


## Usage 
The idea is that the container is a kind of throwaway sandbox in which we can constrain the agent. The original motivation is my paranoia about data loss, so at the time of writing there isn't any specific defense against prompt injection, data exfiltration, etc. The imagined workflow looks like 

- Clone this repo 
- Run `make install`. This builds the image and the provider proxy, and installs the `clanker` CLI with `uv tool install --editable ./cli` (so it needs [uv](https://docs.astral.sh/uv/)). The install is editable because the CLI finds the Dockerfile and `skills/` in this checkout, so keep the clone where it is. `make install-cli` installs only the CLI.
- `~/.local/bin` must be on `$PATH`.
- Then `cd to/where/project/is && clanker` starts a session with the project mounted at `/workspace`. `clanker --help` lists the other commands (`prompt`, `resume`, `log`, `sessions`, `status`, `stop`).


# Design documents

- [The provider proxy as a sidecar container](docs/proxy-sidecar.md) (draft): the planned replacement for the host proxy service described below, plus the container settings, the proxy's trace format and where policy will fit.


# Proxy setup
Communication between the agent and container is proxied through a separate process. This is implemented as a long running process in a platform specific way. 

## On Linux 
Copy `proxy/clanker-proxy.service` to somewhere like `~/.config/systemd/user/clanker-proxy.service`. Then do

```bash
systemctl --user enable --now clanker-proxy.service
```
to manually start the service.


## On OSX

Copy `proxy/com.clanker.provider-proxy.plist`  to `~/Library/LaunchAgents/com.clanker.provider-proxy.plist`. Load the agent once by doing

```bash
launchctl load ~/Library/LaunchAgents/com.clanker.provider-proxy.plist
```
On newer OSX this might be 

```bash
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.clanker.provider-proxy.plist
```
