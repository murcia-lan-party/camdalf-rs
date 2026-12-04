# Camdalf 3: consola de control PTZ de baja latencia

Camdalf controla cámaras PTZ (pan, tilt, zoom y enfoque) desde un ordenador y
envía su vídeo a OBS. Esta versión está escrita en Rust y su prioridad es que
el retardo entre tocar un mando y ver el movimiento sea el mínimo posible.

Cámaras probadas en el diseño (todavía no en campo con esta versión):

- Novatek NT98566 con firmware Xiongmai/NETSurveillance: ONVIF en el puerto
  8899, DVRIP (Sofia) en el 34567, RTSP
  `user=..&password=..&channel=1&stream=0.sdp?real_stream`.
- Dahua OEM «IPD-E2A5L18»: ONVIF en el puerto 8999, RTSP `/1/h264major`,
  CGI `/form/setPTZCfg`.

La versión anterior en Python está en el repositorio original `camdalf-gui`.
Esta versión lee el mismo fichero de
cámaras (`~/.config/camdalf/cameras.json`).

## Qué hace distinto para reducir el retardo

- **Movimiento**: la velocidad que pides se envía en el mismo fotograma en que
  pulsas. No hay cola de órdenes: si la cámara va lenta, se envía sólo la
  última velocidad. La parada va por una conexión propia, no espera detrás de
  nada y se repite. Si la cámara lo admite, se usa el canal del fabricante
  (DVRIP o `/form`), que es más rápido que ONVIF.
- **Vídeo**: RTSP con retina, decodificación con FFmpeg (VAAPI en la GPU
  Intel) y el fotograma NV12 va tal cual a la GPU. La conversión a color y el
  escalado los hace un shader. Siempre se pinta el último fotograma y nunca se
  espera a una marca de tiempo. La ventana usa presentación Mailbox con un
  solo fotograma en cola (o Fifo si la pantalla no admite Mailbox).
- **OBS**: el vídeo se publica como cámara PipeWire, sin pasar por la captura
  de pantalla.

La guía paso a paso de montaje, configuración y pruebas está en
[PUESTA_EN_MARCHA.md](PUESTA_EN_MARCHA.md).

## Compilar

No hace falta Rust en el sistema: se compila en el contenedor toolbox
`camdalf-dev` (Fedora 44).

    ./build.sh            # target/release/camdalf y camdalf-mock
    ./build.sh --test     # además pasa las pruebas

## Arrancar

    ./camdalf

El lanzador ejecuta Camdalf dentro del runtime Flatpak
`org.freedesktop.Platform//26.08`. Ese runtime trae FFmpeg con VAAPI para
H.264 y H.265. Si el runtime no está instalado, arranca en el sistema con un
aviso; en ese caso sólo funciona H.264 por software.

- `./camdalf --host`: fuerza el arranque sin Flatpak.
- `RUST_LOG=debug ./camdalf`: registro detallado.
- `./camdalf --help`: muestra todas las opciones (`--config`, `--present`,
  `--selftest`…).

Las fotos se guardan en `~/Imágenes/Camdalf/`.

## Atajos

| Tecla | Acción |
|---|---|
| Flechas o A D W S | Mover mientras se mantiene pulsada |
| Mayús + mover | Movimiento fino (30 % de la velocidad) |
| E o + / Q o - | Zoom acercar / alejar |
| R / F | Foco cerca / lejos |
| T | Enfocar ahora |
| Espacio o Esc | **PARAR todo** |
| 1 … 9 | Ir al preset 1 … 9 de la lista |
| H | Posición inicial (Home) |
| P | Focus peaking sí/no |
| M | Lupa ×2 / ×4 / no |
| F11 o doble clic en el vídeo | Vista limpia, sin paneles |
| F1 | Ayuda |

Ratón sobre el vídeo:

- **Arrastrar** funciona como un joystick: la velocidad crece con la
  distancia al punto donde pulsaste.
- **Rueda**: zoom mientras gira.
- **Clic** (en modo AF por zona): enfoca esa zona.
- **Clic derecho**: cambia la zona que se mide.

Mando (si hay uno conectado):

- Palanca izquierda: mover.
- Gatillos o palanca derecha: zoom.
- LB / RB: foco cerca / lejos.
- A: enfocar ahora.
- B: parar.
- Cruceta: presets 1–4.
- Start: Home.

Las teclas no hacen nada mientras escribes en un campo de texto. La cámara se
para sola si la ventana pierde el foco, si se abre la ayuda o si cierras el
programa.

## Modos de enfoque (pestaña Enfoque)

| Modo | Qué hace |
|---|---|
| AF continuo de la cámara | La cámara enfoca sola. Sólo aparece si la cámara anuncia autoenfoque. |
| Manual | Cerca/lejos mientras pulsas, o pasos fino/medio/grueso. Al cambiar de sentido se compensa la holgura calibrada. Hay un deslizador de posición si la cámara la informa. |
| Un toque | «Enfocar ahora» hace una pasada de AF y bloquea el foco. Usa el AF nativo de la cámara si existe; si no, un AF por contraste en el centro. |
| AF por zona (clic) | Haz clic en el sujeto: se enfoca esa zona y se bloquea. |
| Reenfocar tras mover | Al terminar un movimiento, un zoom o un preset, espera a que la imagen se asiente y enfoca una vez. |

Los modos que la cámara no permite salen en gris con el motivo.

Ayudas para enfocar a mano:

- Medidor de nitidez con máximo y gráfica de los últimos 20 s.
- Focus peaking: los bordes nítidos se marcan en rojo.
- Lupa ×2 / ×4 sobre la zona.
- «Barrido completo»: recorre todo el foco.

**Calibra una vez cada cámara** con «Calibrar retardo y holgura». Así el AF
por software tarda unos 9 s en lugar de 20–30 s. El resultado se guarda en el
perfil de la cámara. Si haces la prueba de retardo de Diagnóstico con el foco
sin calibrar, su mediana se guarda como retardo del enfoque.

## OBS

**Vídeo**

1. Activa «Publicar como cámara PipeWire» en la pestaña OBS (viene activado).
2. En OBS: Fuentes → + → «Dispositivo de captura de vídeo (PipeWire)» →
   dispositivo «Camdalf».

**Control y tally**

1. En OBS: Herramientas → Ajustes del servidor WebSocket → activar (puerto
   4455) y copiar la contraseña.
2. En Camdalf: «Conectar con OBS», pega la contraseña y pulsa Aplicar.
3. «Fuente en OBS» debe coincidir con el nombre de la fuente de esta cámara.
   Con OBS conectado, «Crear la fuente en OBS» la añade por ti.

Qué consigues con esto:

- **Tally**: un marco rojo cuando la cámara está en programa y verde cuando
  está en vista previa, y una marca en la barra de estado.
- **Escena → preset**: en la tabla de escenas, asigna un preset a cada escena.
  Al ponerla en vista previa (modo estudio), la cámara va a ese preset. Por
  defecto no se mueve si la cámara está en programa.

**Plan B**: captura la ventana de Camdalf en vista limpia (F11) y desactiva
las superposiciones que no quieras en la señal (pestaña Control).

## Prueba en campo

1. **Conexión**: crea la cámara (plantilla RTSP, «Detectar» el puerto ONVIF)
   y pulsa «Aplicar y conectar». En la barra de estado deben aparecer el
   modelo, el canal PTZ y el RTT.
2. **Vídeo**: en Diagnóstico, comprueba lo siguiente:
   - El decodificador es VAAPI.
   - «Red a imagen» está por debajo de 10 ms.
   - Los fotogramas clave van cada 1 s. Si no, pulsa «GOP = fps».
   - No hay B-frames.
   - Usa el flujo secundario o 1080p para el directo.
3. **Retardo de entrada por canal**:
   1. Apunta a algo con detalle.
   2. En Diagnóstico → «Prueba de retardo», pon 10 repeticiones y pulsa
      «Iniciar prueba».
   3. Anota el mínimo, la mediana y el máximo.
   4. En Conexión, cambia «Canal PTZ» y repite: ONVIF frente a DVRIP en la
      Novatek, y ONVIF frente a `/form` en la Dahua OEM. La tabla guarda
      cada pasada para comparar.
   5. Deja el canal con la mediana más baja.
4. **Enfoque**:
   1. «Calibrar retardo y holgura» con la cámara quieta, en una escena con
      detalle.
   2. Prueba «Enfocar ahora», «AF por zona» (clic en sujetos a distintas
      distancias) y «Reenfocar tras mover» con presets.
   3. Si «Cerca» aleja, marca «Invertir cerca/lejos».
5. **OBS**: comprueba que «OBS conectado al vídeo» sale en verde, que el tally
   cambia y que la escena → preset mueve la cámara antes del corte.

Prueba automática (sin cámara real, con la cámara simulada):

    target/release/camdalf-mock --onvif-port 8899 &
    ./camdalf --config prueba.json --selftest 30   # JSON por stdout; sale con 1 si falla

donde `prueba.json` tiene una cámara con host `127.0.0.1` y puerto ONVIF 8899.

## Problemas frecuentes

- **«Decodificando por software»**: arranca con `./camdalf`, no con
  `--host`. Comprueba que `flatpak info org.freedesktop.Platform//26.08`
  funciona.
- **H.265 no se ve**: fuera de Flatpak no hay decodificador. Usa el lanzador
  o cambia la cámara a H.264.
- **La imagen tarda en salir al conectar o se congela tras un corte**: el
  intervalo de fotogramas clave es largo. En Diagnóstico pulsa «GOP = fps».
- **La cámara no se mueve o tarda**: mira el RTT y el «Por qué este canal» en
  Diagnóstico. Prueba a forzar ONVIF o el canal del fabricante en Conexión.
- **No se ve en OBS**: el punto de «Vídeo hacia OBS» debe estar en verde. Si
  sale «Esperando a que OBS se conecte», revisa que la fuente de OBS tenga
  elegido el dispositivo «Camdalf».
- **Autenticación de OBS fallida**: copia otra vez la contraseña del servidor
  WebSocket.
- **El enfoque por software no encuentra el punto**: necesita detalle y luz
  en la zona. Calibra la cámara, agranda la zona o usa «Barrido completo».

## Estructura

- `crates/camdalf-core`: tipos compartidos y configuración.
- `crates/camdalf-ptz`: control PTZ (ONVIF, DVRIP, `/form`, Dahua CGI) y
  cámara simulada `camdalf-mock`.
- `crates/camdalf-video`: RTSP, decodificación y salida PipeWire.
- `crates/camdalf-focus`: nitidez, AF por contraste, modos y calibración.
- `crates/camdalf-obs`: obs-websocket (tally, escenas).
- `crates/camdalf-app`: esta interfaz (egui + wgpu), binario `camdalf`.
