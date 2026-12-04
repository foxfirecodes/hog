![a pig](https://images.unsplash.com/photo-1777602981356-4052bc18dac1?q=80&w=600&h=300&auto=format&fit=crop&ixlib=rb-4.1.0&ixid=NHwxMjA3fDA%3D)

# hog

a rusty lil tool for finding out what the HECK is HOGGING all that disk space!

it's a TUI because all the cool kidz use TUIs for everything.

## usage

```bash
hog
```

you should now see a directory tree with file sizes represented as both a bar graph and percentage on the right side of the screen. use your arrow keys to navigate the tree.

good job, you did it.

ok, there is a *little* more to it. there's a few hotkeys to know (there's hints at the bottom of the UI for you if you forget):

 | 
-|-
enter|focus a directory (left arrow to get back out)
/|filter by pattern, literal text or `glob:<glob>`
g|toggle git scope, lets you filter by gitignore and shit
a|toggle between allocated and apparent size (cuz your one character test file probably doesn't actually have 4kb of *shit* in it
r|refresh
q|quit

if there's a particular directory you know is really HOGGIN and it hasn't fully scanned it yet, just expand that directory in the view. it'll prioritize that directory's scan.

## installation

if you are lazy, have cargo installed and like running untrusted code without inspecting it first:

```bash
cargo install --locked --git https://github.com/foxfirecodes/hog.git hog
```

otherwise, you're installing it locally like a pro. if you want to live the easy life, go install [mise](https://mise.jdx.dev/). i'll assume you did, because you're cool like that.

```bash
mise exec -- cargo install --locked --path .
```

BUT WAIT. what if you have this cloned on another computer and are too lazy to clone and build and install it on this one?

LET ME TELL YOU ABOUT MY FRIEND [DEVPLAY](https://github.com/foxfirecodes/devplay).

on the machine hosting the checkout, run `mise run dist`. it runs `mise run setup` to install the Rust targets, then builds `hog` for Linux and macOS on x86-64 and ARM64. devplay picks the right binary for the machine running `dp`.

then, SSH! (**S**SH **s**hit **h**appens)

```bash
dp add hog 'my-machine.local:~/code/hog'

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
