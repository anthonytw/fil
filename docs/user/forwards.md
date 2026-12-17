# Forwards and `fil ports`

A port forward belongs to a session, not to a connection: it survives reconnects, a takeover from another machine, and a detach. When the link is down, connections wait and carry on when it returns; the connections already open stay for a while (`linger`, ten minutes by default) after the client goes.

## Kinds

| Flag | Listens | Connects from |
|---|---|---|
| `-L [BIND:]PORT:HOST:HOSTPORT` | here, on your machine | the host |
| `-R [BIND:]PORT:HOST:HOSTPORT` | on the host | here, your machine |
| `-D [BIND:]PORT` | here, a SOCKS proxy | the host |

```sh
fil devbox -L 5173            # localhost:5173 here → port 5173 on devbox
fil devbox -L 8080:db.example.net:5432
fil devbox -R 9000            # port 9000 on devbox → localhost:9000 here
fil devbox -D 1080            # a SOCKS proxy on localhost:1080 that connects from devbox
fil devbox build -L 5173      # the same, for the session "build"
```

The specs are written as in ssh, with these differences:

- `-L PORT` and `-R PORT` mean the same port on the other side's localhost. (ssh's `-R PORT` alone is a SOCKS proxy on the remote; fil has none.)
- **A bare port binds loopback**, on both ends. A `BIND` of `*` or an empty one is every interface, IPv4 and IPv6, and must be written. `0.0.0.0` is every IPv4 interface only, and `[::]` every IPv6 one; `localhost` is loopback on both.
- `-R 0:HOST:HOSTPORT` asks the host for a free port.
- Hosts may be an IPv4 address, a bracketed IP address (`[2001:db8::1]`), or a plain host name. There are no Unix-socket forms, no service names, and `127.1` is refused.
- Repeat a flag for more forwards. A run carries at most 64. Repeating a spec keeps it once, and a later one with the same bind and port but another target replaces it. Two different entries that would listen on the same port are an error.
- A `-L` or `-D` port that can't be bound is reported before your terminal goes raw (a `-R` that the host can't bind is reported later, when the host tries). The `forward_failure` setting in your [config](config.md) decides whether that is only a warning (the default) or ends the run with status 255, like ssh's `ExitOnForwardFailure`.

The list of forwards a host should have can also live in your config; see [`config.toml`](config.md).

## Forwards without a terminal: `-N`

`-N` holds a session's forwards with no terminal, as `ssh -N` does: nothing on your screen is the session's, no key is read, and it stays up, reconnecting as any fil does, until you stop it with Ctrl-C (or SIGTERM). It runs in the background, from a script, or from a service manager just as well.

```sh
fil -N devbox -L 5432         # localhost:5432 here → port 5432 on devbox, until Ctrl-C
fil -N devbox db -R 9000 -A   # in the session "db", with your agent relayed to it
fil -N devbox -L 5432 &       # in the background
```

- It needs something to hold: a forward (a flag, or your config's `forward`) or `-A`. With neither it exits with status 2 and connects nowhere.
- The session is `tunnel` unless you name one, not `main`, so it never asks to take over the session your shell is attached to. It is an ordinary session with an idle shell on the host: `fil ls` lists it, `fil kill devbox tunnel` ends it, and attaching to it with a terminal takes it over. Attaching `-N` to a session sets its terminal to 80x24, since a tunnel has none: a session you name, whether detached or taken over, has its full-screen programs redraw at that size until you attach again with a terminal. A later 1.x release is planned to keep the size.
- It cannot ask you anything, so it says no: a forward the host asks for (`fil forward`, below) is refused, and a signature `agent = "confirm"` would ask about is refused.
- A session another client holds: if that client is disconnected (an earlier tunnel that was killed, slept or lost its network without detaching), `-N` takes the session over and says so; if it is connected, `-N` leaves it alone and exits 1. `--take-over` takes it either way: give it to a tunnel that runs unattended (a service, a script) and must win.
- A signal it was started with ignored stays ignored, so `nohup fil -N devbox -L 5432 &` survives closing the terminal.
- What it has to say goes to stderr: when it holds the forwards, when the link is lost and back, and how it ended.
- Ctrl-C detaches it and exits 0: the host's `-R` ports then refuse connections at once. Ctrl-C before it is attached (during the ssh login) exits 255, as `ssh -N` does. If the session ends it exits with the shell's status; taken over or detached elsewhere, or held by a connected client, 1; a forward that fails under `forward_failure = "exit"`, 255.

## Adding and removing forwards later

```sh
fil forward devbox -L 5173        # add to the session "main" on devbox
fil forward devbox build -R 9000  # to the session "build"
fil forward devbox --rm 5173      # remove the forward that listens on 5173
fil forward devbox --rm -L 5173   # when a -L and a -R share the port, say which
```

Inside a session, leave the host out: `fil forward -L 5173` works on this session, which is `$FIL_SESSION`. The attached client **asks you once** before it listens or connects for a forward added this way, since it may have been asked for by a process on the host. `remote_requests` in your config can answer `deny` instead. Some requests are refused **without asking**: a `-L` or `-D` bound beyond loopback, a `-R` bound beyond loopback, and a `-R` to a target beyond loopback. After three requests in a row are refused (answered no, or not answered), every further one in this run is refused without asking. The first few such refusals are still shown on your terminal.

A request you turn down (you answer no, or do not answer within 30 seconds, or it comes after three such in a row) is removed from the session, and so is one that cannot listen on your machine (its port is in use, a privileged port, an address your machine does not have) or, for a `-R`, on the host: `fil ports` does not keep a forward that nobody will confirm. A `-R` refused by the host's [server policy](policy.md) stays, and starts if the policy allows it later. A `fil -N` tunnel, which cannot ask, and `remote_requests = "deny"` refuse requests but leave them for the next client to attach.

Your answer lasts for your client's run: a new attach (running `fil devbox` again, taking the session over or back, or attaching from another machine) asks again about each request, and a request turned down then is removed, even one you allowed before.

Inside a session, `fil forward -L/-R/-D` waits for the answer (up to 40 seconds) and says how it went, so a script or an agent that runs it knows:

| Outcome | Exit status |
|---|---|
| confirmed, and listening | 0 |
| no client attached: the next one to attach asks | 0 |
| turned down on your machine, or it cannot listen there | 1 |
| it cannot listen on the host (`-R`): the entry is removed a few seconds later | 1 |
| refused by the host's server policy: the entry stays for when the policy allows it | 1 |
| still not answered after 40 seconds (other questions were ahead of it, a `fil -N` or `remote_requests = "deny"` holds the session, or its link is down) | 1 |

From your machine (`fil forward devbox -L 5173`) it does not wait: the question is on the terminal in front of you.

## `fil ports`

```sh
fil ports devbox            # every session on devbox
fil ports devbox build      # one session
fil ports                   # inside a session: every session, this one marked ▶
fil ports devbox --json     # machine-readable (schema 1)
```

It shows one table of every session's forwards, each with the process behind it and, when they were used, its connections, traffic and last use; then what else is listening, with the one command that would forward it. Inside a session, that session's rows are marked `▶` and come first. A sample, run inside `main`:

```text
$ fil ports devbox
 fil ports · devbox · 2 sessions
  ▶  main   attached from laptop since 09:12
     build  not attached

 FORWARDS
     SESSION  KIND  ON YOUR MACHINE          ON THE HOST     STATE        SERVICE
  ▶  main     -L    localhost:5173      ━━▶  localhost:5173  ● listening  vite (pid 41872, ~/app) · HTTP 200 "Vite + React" · http://localhost:5173 · 2 open · 14 MB↓ 220 KB↑ · now
  ▶  main     -R    localhost:9000      ◀━━  127.0.0.1:9000  ● listening  1 waiting for the link
     build    -L    localhost:6379      ━━▶  localhost:6379  ◌ waiting    no client has bound it

 ALSO LISTENING ON THE HOST
     PORT  ADDRESS    SESSION  PROCESS                     SERVICE
  ▶  8000  0.0.0.0 ⚠  main     python3 (pid 42110, ~/tmp)  HTTP 200 "Directory listing for /" · ⚠ reachable from the network · to forward: fil forward devbox main -L 8000
     5432  127.0.0.1  ·        postgres (pid 1201)         Postgres

    + 1 port held by other users (fil ports --json lists them)

 AGENT
  ▶  main  relayed to your machine · 1 open · 14 requests · last used 10:40
```

- **STATE:** `● listening`; `◌ waiting` (no client has bound it yet); `? confirm` (the host asked for it and no client has confirmed it yet); `✖` with why it failed (`refused` by policy, `port in use`, `denied`, `no address`). On a terminal they are colored; `NO_COLOR` or a pipe drops the color and keeps the symbols.
- A **⚠** marks anything bound beyond loopback, and a forward whose target is held by another user's listener. Other users' listeners are a count (`--json` lists their port and address).
- A forward the host's [server policy](policy.md) refuses says so on its row, with the setting that decided. Refused forwards and a refused agent are listed under `REFUSED BY SERVER POLICY`.
- An incomplete answer says why (a host without `/proc/net/tcp`, a timeout, the 256-row cap).
- **Probes.** To label what is listening (TLS, an HTTP `HEAD`, a Postgres or Redis greeting), fil connects to the listeners that are yours and on loopback: the `-L` targets and the ones started in a session, at most 300 ms per port. A probe is a real connection: a web framework runs its handler for a `HEAD`, a one-shot listener is used up, and Postgres logs a line. `--probe` also probes your other listeners; they are often tunnels (`ssh -L`, `kubectl port-forward`), and a probe through one reaches whatever it leads to, so a known forwarder is never probed. `probe = "off"` in [`daemon.toml`](daemon.md) turns probing off altogether.

`~#`, typed after Enter in a session, shows the forwards and the agent's use on your terminal.

## Who can reach a `-R` port

A `-R` listener on the host is on `127.0.0.1`, which every user on that host can reach, as with `ssh -R`. To narrow it to your own connections, set `remote_peers = "same-user"` in the host's [`daemon.toml`](daemon.md): a connection from another user, or one whose owner can't be told, is reset before a byte reaches your machine. On a macOS host there is no way to look the owner up, so under `same-user` every `-R` connection is refused.

A `-R` bind beyond loopback is honoured only where the host's [server policy](policy.md) allows it (`GatewayPorts`). The host never learns a `-R` target on your own network (it sees `(client network)`), nor a `-L` or `-D` bind that is your machine's own LAN address.
