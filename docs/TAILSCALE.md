# Entrar a Rede desde fuera de casa con Tailscale

Rede no depende de Tailscale: solo escucha donde le dices. Tailscale es una carretera privada y
cifrada entre tus dispositivos, y no hay que abrir ningún puerto en el router.

## Una vez

1. Crea una cuenta gratuita en tailscale.com (con Google o GitHub). No hace falta pagar nada.
2. Instala Tailscale en **la Raspberry Pi** (donde corre el hub), en **el móvil** y en **el portátil**,
   e inicia sesión con la misma cuenta en los tres.
   - Pi: `curl -fsSL https://tailscale.com/install.sh | sh` y luego `sudo tailscale up`.
   - Móvil: la app de Tailscale. Portátil: https://tailscale.com/download
3. El hackintosh (Big Sur) no puede: Tailscale pide macOS 12. Sigue entrando por la LAN, como hasta ahora.
4. En la Pi, mira su dirección de Tailscale: `tailscale ip -4` (empieza por `100.`).

## Cada vez

Arranca el hub **después** de que Tailscale esté activo, para que su dirección entre en el certificado:

```bash
rede hub --bind 0.0.0.0
```

El hub imprime sus direcciones y marca la de Tailscale. Con el móvil con **datos móviles** (wifi apagada)
abre `https://100.x.y.z:7070`, acepta el aviso del certificado una vez e inicia sesión.

Si quieres entrar por el nombre que Tailscale pone a la Pi (MagicDNS, por ejemplo `pi.tu-red.ts.net`),
arráncalo con `rede hub --bind 0.0.0.0 --name pi.tu-red.ts.net`.

## Qué protege y qué no

- Tailscale cifra el trayecto y solo deja entrar a tus dispositivos. Rede añade su propio HTTPS por encima.
- Tu cuenta de Tailscale pasa a ser una llave de tu red: usa una contraseña fuerte y verificación en dos pasos.
- Si cambia la dirección de Tailscale, reinicia el hub (el certificado se renueva con la misma clave, así que
  los agentes siguen conectando).
- Sigue sin haber que abrir nada en el router.

## Si no quieres depender de Tailscale

Funciona igual con cualquier VPN que te dé una dirección privada (WireGuard propio, Headscale...):
`--bind 0.0.0.0` y `--name` con el nombre que uses.
