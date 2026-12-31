# Release notes draft: update every device in a room

Not published. For the first release that contains mistlib 0.8.0-beta.10 or
later. Do not use it for a release that still contains 0.8.0-beta.7: the problem
was not measured there. The decision behind it is in
[issue-24-2026-12-31.ja.md](issue-24-2026-12-31.ja.md).

Before publishing:

1. Check `MISTLIB_REF` in `.github/workflows/release.yml` at the tag. If later
   measurements changed the picture, change the text.
2. Replace every `VERSION` below with the release's version, without the `v`.
3. The release workflow does not read this file. Put both texts above the
   generated notes, in `body` of the workflow before tagging or by editing the
   release afterwards.

## English

### Update every device in a room

If a room has three or more devices and some still run an older MISTL, a device
on this version may not get its direct connections back after it restarts.
**Update MISTL on every device that shares a room.**

- **Affected versions:** v0.3.0 and v0.4.0-beta.1, when two or more devices in the
  room run them. One can be enough. Releases before v0.3.0 were not tested; update
  them too. The problem did not appear with the mistlib version in v0.4.0-beta.2
  to v0.4.0-beta.4, but the same version everywhere is still the safest choice.
- **Symptom:** after a device on this version restarts, some of the other devices
  stay disconnected from it. Messages may still arrive through another device, but
  do not rely on that. Waiting may not help.
- **What to do:** run `mistl --version` on each device and install this version
  where it is older:

  ```sh
  mistl update install VERSION
  mistl daemon restart
  ```

  Restarting shuts down running VMs and interrupts streams and tunnels. On v0.3.0
  and v0.4.0-beta.1, follow
  [Moving from an older release](https://github.com/tik-choco/mistl/blob/vVERSION/docs/updates.md#moving-from-an-older-release)
  first: their updater does not keep a copy of the old version. If a device is still
  missing once all of them are updated, restart that device again.

Automatic updates may not reach every device. v0.3.0 is not offered prereleases
unless `update.prerelease = true`.

<details>
<summary>Measurements</summary>

They are from mistlib, the connection library in MISTL, not from MISTL itself:
three peers on one Linux machine, six trials per case. With two peers on the
mistlib version of v0.3.0 or v0.4.0-beta.1, the restarted newer peer had both direct
connections back within 45 seconds in 2 of 6 trials. With one such peer it was 2 of 6
(v0.3.0) and 4 of 6 (v0.4.0-beta.1). With the mistlib version of v0.4.0-beta.2 to
beta.4 it was 6 of 6.
[Details](https://github.com/tik-choco-lab/mistlib/blob/main/COMPATIBILITY.md#a-restarted-peer-in-a-room-with-older-versions).
</details>

## 日本語

### 同じルームの MISTL を全台更新してください

3台以上のルームに古い MISTL が残っていると、この版の端末を再起動したあと、直接接続が戻らないことがあります。
**同じルームを使うすべての端末で、MISTL を更新してください。**

- **該当する版**：v0.3.0 と v0.4.0-beta.1 が、ルームに2台以上ある場合です。1台だけでも起きることがあります。
  v0.3.0 より前の版は試していませんが、同じように更新してください。
  v0.4.0-beta.2〜beta.4 が使う mistlib では起きませんでしたが、全台を同じ版にそろえるのが確実です。
- **症状**：この版の端末を再起動すると、ほかの端末の一部とつながらないままになります。
  別の端末を経由してメッセージが届くことはありますが、あてにはできません。待っても戻らないことがあります。
- **対処**：各端末で `mistl --version` を実行し、古ければこの版を入れます。

  ```sh
  mistl update install VERSION
  mistl daemon restart
  ```

  再起動すると、動いている VM は停止し、配信とトンネルは途切れます。
  v0.3.0 と v0.4.0-beta.1 の更新機能は元の版の控えを残さないので、先に
  [古い版からの移行手順](https://github.com/tik-choco/mistl/blob/vVERSION/docs/updates.md#moving-from-an-older-release)（英語）を読んでください。
  全台を更新してもつながらない端末があれば、その端末をもう一度再起動してください。

自動更新だけでは全台に届かないことがあります。v0.3.0 には、`update.prerelease = true` にしない限りプレリリースが案内されません。

<details>
<summary>測定の内容</summary>

MISTL 本体ではなく、接続に使うライブラリ mistlib での測定です。1台の Linux で3つのピアを動かし、条件ごとに6回試しました。
v0.3.0 または v0.4.0-beta.1 と同じ mistlib が2台あるとき、再起動した新しい側の直接接続が45秒以内に両方とも戻ったのは、どちらも6回中2回でした。
1台のときは、v0.3.0 相当で6回中2回、v0.4.0-beta.1 相当で6回中4回でした。
v0.4.0-beta.2〜beta.4 と同じ mistlib では、6回とも戻りました。
[詳細（英語）](https://github.com/tik-choco-lab/mistlib/blob/main/COMPATIBILITY.md#a-restarted-peer-in-a-room-with-older-versions)
</details>
