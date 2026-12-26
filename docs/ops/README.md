# 운영 안내

캠페인을 서비스로 오래 돌리는 사람을 위한 순서와 점검표다. 명령과 설정의 자세한 뜻은 [CLI 안내](../guide/cli.md)에, 안전한 구성은 [보안 안내](../security/README.md)에 있다.

> 유닛은 문법과 명령만 시험했고, 패키지는 CI가 컨테이너에서 설치해 본다. **실제 systemd 서비스로, 또 SELinux가 강제 모드인 RHEL에서 오래 돌린 기록은 아직 없다.** 처음 며칠은 저널을 지켜보기 바란다.

## 서버에 올리기

1. RPM이나 DEB를 설치한다([RPM과 DEB](../guide/cli.md#rpm과-deb)). 사용자 `treadmill`과 `/var/lib/treadmill`, `/etc/treadmill`이 생긴다.
2. `/etc/treadmill/<이름>.env`에 토큰, 웹훅 주소, 필요한 `PATH`를 적고 `chmod 600` 한다.
3. 캠페인을 만든다. 상태가 그 사용자의 것이어야 하므로 그 사용자로 한다.

   ```
   sudo -u treadmill env STATE_DIRECTORY=/var/lib/treadmill \
       treadmill init --campaign demo --mission "…" --repo <레포 주소>
   ```

4. 같은 방식으로 `treadmill doctor --campaign demo`를 돌려 `warn`과 `fail`을 없앤다. 환경 파일의 토큰은 systemd가 읽는 것이라, 손으로 돌릴 때는 따로 줘야 한다.
5. 틱을 한 번 돌리고 저널을 본다.

   ```
   systemctl start treadmill@demo.service
   journalctl -u treadmill@demo.service -e
   ```

6. 타이머 둘을 켠다. 하나는 일하게 하고 하나는 조용하지 않은지 본다.

   ```
   systemctl enable --now treadmill@demo.timer treadmill-watchdog@demo.timer
   ```

상주시키는 방식과 캠페인 여럿을 한 엔진에 맡기는 방식은 [상주하는 엔진으로](../guide/cli.md#상주하는-엔진으로)에 있다.

### 손으로 명령을 내릴 때

상태는 사용자 `treadmill`의 것이고 `/var/lib/treadmill` 아래에 있다. 셸에서 그냥 `treadmill status`라고 하면 자기 홈 디렉터리에서 찾으므로 캠페인이 없다고 나온다. 서비스가 쓰는 캠페인을 짚는 짧은 이름을 셸에 만들어 둔다.

```
tm() { sudo -u treadmill treadmill --state-dir /var/lib/treadmill/demo "$@"; }
```

아래에서 `tm`은 이것이다. 캠페인이 여럿이면 `demo` 자리를 바꾼다.

## RHEL 계열에서

- **사용자 네임스페이스.** 샌드박스에 필요하다. `sysctl user.max_user_namespaces`가 0이면 켠다. `doctor`가 실제로 한 번 가둬 보고 말한다.
- **자원 상한.** `treadmill`은 로그인하지 않는 사용자라 `loginctl enable-linger treadmill`과 환경 파일의 `XDG_RUNTIME_DIR=/run/user/<uid>`가 필요하다. CPU 상한은 컨트롤러 위임도 있어야 한다([쓰는 양에 상한 두기](../guide/cli.md#쓰는-양에-상한-두기)).
- **SELinux.** 끄지 않는다. 막힌 것이 있으면 `ausearch -m avc -ts recent`의 출력을 이슈로 알려 주기 바란다. 필요한 정책은 그것을 보고 정한다.
- **홈 디렉터리.** 유닛이 `/home`을 가린다. 에이전트 CLI와 그 로그인은 `/var/lib/treadmill` 아래에 둔다.

## 날마다 보는 것

```
tm report --since 24h                          # 하루의 병합, 실패, 비용
systemctl --failed                              # 감시가 알릴 것이 있으면 여기에 보인다
```

사람을 기다리는 변경이 있으면 [사람에게 넘어온 변경](../guide/cli.md#사람에게-넘어온-변경)대로 정한다. 웹훅을 걸어 두면 이런 순간에만 알림이 온다.

## 백업

잃으면 안 되는 것은 `/var/lib/treadmill/<이름>/ledger/`다. 나머지는 레포와 저널에서 다시 만들어진다(지난 실행의 출력은 빼고).

- **원장 미러를 켜는 것이 가장 쉽다.** 이터레이션이 끝날 때마다 저널의 사본이 레포의 브랜치로 간다([저널의 사본](../guide/cli.md#저널의-사본과-다른-기계에서-이어받기)). 저널을 레포의 독자가 읽게 된다는 것만 받아들일 수 있으면 된다.
- 파일로 백업하려면 엔진이 쉬는 동안 디렉터리째 복사한다. `treadmill --state-dir <사본> ledger verify`가 통과하는 사본이 쓸 수 있는 사본이다.
- 백업에서 되돌린 저널은 그 뒤에 일어난 일을 모른다. 미러가 있으면 백업이 아니라 `ledger restore`로 되살린다.

## 업그레이드

1. `CHANGELOG.md`에서 **호환 깨짐**을 찾는다.
2. 새 패키지를 설치한다. 돌고 있는 엔진은 하던 대로 끝까지 간다.
3. 타이머 방식은 다음 틱부터 새 버전이다. 상주 방식은 `systemctl restart treadmill-run@demo`를 한다. 이터레이션 한가운데여도 하던 단계부터 이어받는다.
4. `tm ledger verify`와 `tm doctor`로 확인한다.

옛 버전은 새 버전이 쓴 저널을 읽지 못할 수 있다. 그때는 종료 코드 3으로 멈추고 파일을 건드리지 않는다. 되돌아갈 생각이 있으면 업그레이드 전에 저널을 복사해 둔다.

## 문제가 생겼을 때

| 보이는 것 | 뜻 | 할 일 |
|---|---|---|
| 웹훅 `halted`, 틱의 종료 코드 4 | 엔진이 스스로 섰다 | `tm status`가 이유를 말한다. 까닭을 없앤 뒤 `tm resume` |
| `watchdog`의 종료 코드 7 | 정지했거나 너무 오래 조용하다 | `systemctl list-timers 'treadmill*'`로 타이머가 도는지, `tm status`로 무엇을 기다리는지 본다 |
| `treadmill@…`이 `systemctl --failed`에 있다 | 설정을 읽지 못했거나 원장에 문제가 있다 | `journalctl -u`의 마지막 줄. 원장이면 [원장에 문제가 생겼을 때](../guide/cli.md#원장에-문제가-생겼을-때) |
| 종료 코드 5 | 다른 엔진이 그 캠페인을 쥐고 있다 | 타이머와 상주 엔진을 함께 켜지 않았는지 본다 |
| 같은 항목이 거듭 실패한다 | 엔진이 두 번 실패한 항목은 제쳐 둔다 | `tm history`로 이유를 보고, 고친 뒤 `tm backlog release` |
| 웹훅 `stalled`, `status`의 `headway` 줄 | 병합은 되는데 래칫 지표가 나아지지 않는다. 캠페인은 계속 돈다 | `tm history`로 무엇을 해 왔는지 본다. 할 일이 끝났으면 `tm pause`, 아니면 백로그에 다음 방향을 적어 올린다 |
| 당장 멈춰야 한다 | | `tm stop`(하던 것까지), 급하면 `systemctl stop 'treadmill@demo*' 'treadmill-run@demo*'`. 어느 순간에 끊겨도 원장은 괜찮다 |

버그로 보이면 `tm doctor`와 `tm ledger verify`의 출력을 이슈에 붙인다. 주소와 토큰은 지운다.
