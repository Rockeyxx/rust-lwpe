#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo build --release --workspace
app=target/AppDir
rm -rf "$app"
mkdir -p "$app/usr/bin"
cp target/release/rust-lwpe target/release/rust-lwpe-gui "$app/usr/bin/"
web=$(ls -t target/release/build/rust-lwpe*/*/rust-lwpe-web target/release/build/rust-lwpe/*/out/rust-lwpe-web 2>/dev/null | head -n1)
[ -n "$web" ] && cp "$web" "$app/usr/bin/"
cp contrib/rust-lwpe-gui.desktop contrib/rust-lwpe.svg "$app/"
cat > "$app/AppRun" <<'RUN'
#!/bin/sh
bin="$(dirname "$(readlink -f "$0")")/usr/bin"
[ $# -gt 0 ] && exec "$bin/rust-lwpe" "$@"
exec "$bin/rust-lwpe-gui"
RUN
chmod +x "$app/AppRun"
if command -v appimagetool >/dev/null; then
    ARCH=x86_64 appimagetool "$app" target/rust-lwpe-x86_64.AppImage
else
    echo "AppDir ready at $app; install appimagetool to pack it into an AppImage"
fi
