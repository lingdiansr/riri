# AUR

`PKGBUILD` and `.SRCINFO` are the recipe published on the AUR as `riri-git`,
a split package that also produces `riri-portal-git`.

The AUR repository only accepts pushes to `master`, and its Git root contains
just these two files. To publish a change:

```sh
git clone ssh://aur@aur.archlinux.org/riri-git.git /tmp/riri-aur
cp PKGBUILD .SRCINFO /tmp/riri-aur/
cd /tmp/riri-aur
git add PKGBUILD .SRCINFO
git commit -m "..."
git push
```

Regenerate `.SRCINFO` after every `PKGBUILD` edit; `makepkg --printsrcinfo`
writes it. A stale `.SRCINFO` is what the AUR web interface and every AUR
helper read, so a `PKGBUILD` change without it is invisible.

`pkgver` is `26.04.1`, not the `riri-v0.1.0` tag: `provides=niri=$pkgver` has to
satisfy a dependency that asks for niri 26.04. The tagged release is still
`riri-v0.1.0`.
