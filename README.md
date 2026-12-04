![a pig](https://images.unsplash.com/photo-1777602981356-4052bc18dac1?q=80&w=600&h=300&auto=format&fit=crop&ixlib=rb-4.1.0&ixid=NHwxMjA3fDA%3D)

# hog

a rusty lil tool for finding out what the HECK is HOGGING all that disk space!

## installation

if you are lazy, have cargo installed and like running untrusted code without inspecting it first:

```bash
cargo install --git https://github.com/foxfirecodes/hog.git
```

otherwise, if you want to live the easy life, go install [mise](https://mise.jdx.dev/). i'll assume you did, because you're cool like that.

```bash
mise trust
mise install
mise run build
# or just 'cargo build --locked --release'
# output is now @ ./target/release/hog

# OR. if you like $PATHing it up on a sunday afternoon
cargo install --locked --path .
```

BUT WAIT. what if you have this cloned on another computer and are too lazy to clone and build and install it on this one?

LET ME TELL YOU ABOUT MY FRIEND [DEVPLAY](https://github.com/foxfirecodes/devplay).

see. you can just. ssh.

```bash
dp add <host>:path/to/hog
# such as
dp add my-machine.local:~/code/hog

# and then
dp hog
# it'll pull your latest build each time

# or if you like $PATHing it up on a sunday afternoon, and don't want a network roundtrip each time you wanna HOG
dp install hog
hog
```

but wtf am i doing, this readme isn't about devplay. [go check out devplay's repo, you weirdo](https://github.com/foxfirecodes/devplay). you got me rambling! shame on you.

---

> *[the very innovative and highly curated header image is definitely not just the first thing my eyes gravitated towards on unsplash when searching for "pig"](https://unsplash.com/photos/a-close-up-of-a-pigs-face-in-a-barn-Wn4cDLAJAIE)*