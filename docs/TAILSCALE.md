# Entrar a Rede desde fuera de casa con Tailscale

Rede no depende de Tailscale: solo escucha donde le dices. Tailscale es una carretera privada y
cifrada entre tus dispositivos, y no hay que abrir ningún puerto en el router.

En la app, **Ajustes → Fuera de casa** comprueba si Tailscale está instalado y conectado, y «Configurar
automáticamente» hace el paso de «Dejar el hub preparado» de abajo por ti. Lo manual sigue valiendo.

## Una vez

1. Crea una cuenta gratuita en tailscale.com (con Google o GitHub). No hace falta pagar nada.
2. Instala Tailscale en **la Raspberry Pi** (donde corre el hub), en **el móvil** y en **el portátil**,
   e inicia sesión con la misma cuenta en los tres.
   - Pi: `curl -fsSL https://tailscale.com/install.sh | sh` y luego `sudo tailscale up`.
   - Móvil: la app de Tailscale. Portátil: https://tailscale.com/download
3. El hackintosh (Big Sur) no puede: Tailscale pide macOS 12. Sigue entrando por la LAN, como hasta ahora.
4. En la Pi, mira su dirección de Tailscale: `tailscale ip -4` (empieza por `100.`).

## Dejar el hub preparado (una vez)

El hub tiene que escuchar en **todas** las interfaces: si le pusiste `--bind` con la IP de casa, por
Tailscale no contesta. En la Pi, después de `sudo tailscale up`:

```bash
rede install-service hub --bind 0.0.0.0
```

Eso lo reinicia, deja el arranque automático y mete la dirección `100.x` en el certificado. En la app,
«Abrir la web» marca cuál es la de fuera. Con el móvil con **datos móviles** (wifi apagada) y Tailscale
encendido abre `https://100.x.y.z:7070`, acepta el aviso del certificado una vez e inicia sesión.

Para entrar por el nombre que Tailscale pone a la Pi (MagicDNS, p. ej. `pi.tu-red.ts.net`), añade
`--name pi.tu-red.ts.net` a esa orden.

## Un portátil que comparte desde fuera

Para que sus archivos sigan visibles cuando se lo lleva alguien fuera, emparéjalo con la dirección de
Tailscale del hub: en la app, «Opciones avanzadas» → «Dirección del hub»; o `rede join 100.x.y.z:7070`.
Si ya estaba emparejado, antes hay que olvidarlo en el hub («Olvidar» o `rede forget`).

## Qué protege y qué no

- Tailscale cifra el trayecto y solo deja entrar a tus dispositivos. Rede añade su propio HTTPS por encima.
- Tu cuenta de Tailscale pasa a ser una llave de tu red: usa una contraseña fuerte y verificación en dos pasos.
- Si cambia la dirección de Tailscale, reinicia el hub (el certificado se renueva con la misma clave, así que
  los agentes siguen conectando).
- Sigue sin haber que abrir nada en el router.

## Si no quieres depender de Tailscale

Funciona igual con cualquier VPN que te dé una dirección privada (WireGuard propio, Headscale...):
`--bind 0.0.0.0` y `--name` con el nombre que uses.
