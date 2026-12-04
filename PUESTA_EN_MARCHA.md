# Camdalf 3: montaje, configuración y pruebas

Guía paso a paso para dejar Camdalf funcionando en un equipo, configurar las
cámaras y OBS, y comprobar que todo va bien. El día a día (atajos, modos de
enfoque) está en el [README](README.md).

> **Estado**: todo lo descrito está probado contra la cámara simulada. Con
> cámaras reales y con OBS todavía no se ha probado; la sección 7 es la lista
> de lo que hay que comprobar en esa primera prueba.

## 1. Qué hace falta

| Pieza | Para qué | Cómo comprobarlo |
|---|---|---|
| Fedora (Kinoite/Silverblue o normal) con Wayland y PipeWire | Sistema base | — |
| Contenedor toolbox `camdalf-dev` | Compilar (Rust no se instala en el sistema) | `toolbox list` |
| Runtime Flatpak `org.freedesktop.Platform//26.08` | Decodificar H.264/H.265 en la gráfica | `flatpak info org.freedesktop.Platform//26.08` |
| OBS Studio con la fuente «Dispositivo de captura de vídeo (PipeWire)» y servidor WebSocket | Recibir el vídeo y el control | Que la fuente aparezca al pulsar + en Fuentes |
| Red | El equipo debe llegar a la cámara por los puertos de la sección 4 | `ping IP_DE_LA_CAMARA` |

En este equipo el toolbox y el runtime ya están instalados. En uno nuevo:

    toolbox create -c camdalf-dev --distro fedora --release 44
    toolbox run -c camdalf-dev sudo dnf install -y rust cargo clang pkgconf-pkg-config \
        ffmpeg-free-devel pipewire-devel systemd-devel libva-devel

    flatpak install flathub org.freedesktop.Platform//26.08 \
        org.freedesktop.Platform.codecs-extra//26.08-extra

## 2. Compilar

    ./build.sh            # deja target/release/camdalf y camdalf-mock
    ./build.sh --test     # además pasa las pruebas automáticas

La primera compilación tarda varios minutos; las siguientes, segundos.

Cada subida a `main` se compila también en GitHub Actions
(`.github/workflows/build.yml`, Linux x86_64, con caché de dependencias). El
artefacto `camdalf-linux-x86_64` trae el lanzador y los binarios: se
descomprime y se arranca con `./camdalf`, sin compilar. Necesita igualmente
el runtime Flatpak de la sección 1.

## 3. Arrancar

    ./camdalf

Arranca siempre con este lanzador, no con el binario directamente: lo ejecuta
dentro del runtime Flatpak, que es donde está la decodificación por hardware.
Fuera de él (`./camdalf --host`) sólo hay H.264 por software y no hay H.265.

Dentro de Flatpak el programa **sólo ve** estas carpetas: la del proyecto,
`~/.config/camdalf` y `~/Imágenes/Camdalf`. Un fichero pasado con `--config`
tiene que estar en una de ellas (en `/tmp` no lo encuentra).

Opciones útiles:

| Opción | Efecto |
|---|---|
| `--config RUTA` | Usar otro fichero de cámaras |
| `--present auto\|mailbox\|fifo` | Modo de presentación de la ventana (por defecto, auto: Mailbox si se puede) |
| `--selftest SEGUNDOS` | Prueba automática (sección 6) |
| `--no-outputs` | Sin cámara PipeWire, sin OBS y sin mando |
| `RUST_LOG=debug ./camdalf` | Registro detallado |

## 4. Configurar la cámara

Todo se hace en la pestaña **Conexión** y se guarda al pulsar «Aplicar y
conectar».

| Campo | Qué poner |
|---|---|
| Nombre | El que quieras |
| IP / host | La IP de la cámara |
| Puerto ONVIF | Novatek/Xiongmai: **8899**. IPD-E2A5L18: **8999**. El botón «Detectar» lo busca |
| Usuario / Contraseña | Los de la cámara |
| Puerto RTSP | 554 salvo que la cámara use otro |
| Plantilla RTSP | Ver la tabla siguiente |
| Canal PTZ | «Automático» para empezar |
| Puerto DVRIP | 34567 (sólo Xiongmai) |
| Puerto HTTP | 80 (para `/form` y Dahua) |

Plantilla RTSP según la cámara:

| Cámara | Plantilla |
|---|---|
| Novatek NT98566 / Xiongmai | «Novatek/Xiongmai (sdp)» |
| IPD-E2A5L18 | «Dahua OEM (1/h264major)» |
| Dahua o Amcrest genuina | «Dahua (realmonitor)» |
| Hikvision y derivadas | «Hikvision/OEM (h264)» |
| Otra | «Automático (ONVIF)»; si no da vídeo, «Personalizado» y escribe la ruta |

Canal PTZ (por dónde se envían las órdenes de movimiento):

| Opción | Cuándo |
|---|---|
| Automático | Prueba el canal del fabricante y, si no responde, usa ONVIF |
| ONVIF | Funciona en todas; suele ser el más lento |
| DVRIP (Xiongmai) | Novatek/Xiongmai, TCP 34567 |
| /form/setPTZCfg | IPD-E2A5L18 y otras Jidtech |
| Dahua ptz.cgi | Dahua/Amcrest genuinas (sin probar ni en simulación) |

El canal que conviene dejar fijo es el que dé menor retardo en la prueba de
la sección 7.

### Ajustes en la propia cámara

Se cambian en la página web de la cámara (algunos, desde Diagnóstico):

- **Códec**: H.264 es lo más seguro. H.265 sólo funciona con el lanzador.
- **Fotogramas clave**: uno por segundo (GOP igual a los fps). En Diagnóstico,
  el botón «GOP = fps» lo ajusta por ONVIF.
- **Sin B-frames**: añaden retardo.
- **Resolución**: para el directo, 1080p o el flujo secundario. En la pestaña
  Control eliges principal o secundario.

### Dónde se guarda

| Fichero | Contenido |
|---|---|
| `~/.config/camdalf/cameras.json` | Cámaras, enfoque por cámara y OBS. Permisos 600: la contraseña va en claro |
| `~/.config/camdalf/ui.json` | Preferencias de la ventana (peaking, lupa…) |
| `~/Imágenes/Camdalf/` | Fotos |

No hace falta editar `cameras.json` a mano, pero se puede (con el programa
cerrado). Ejemplo mínimo de una cámara:

    {
      "cameras": [
        {
          "name": "Altar",
          "host": "192.168.254.15",
          "onvif_port": 8899,
          "user": "admin",
          "pass": "…",
          "rtsp_main": "user={user}&password={pass}&channel=1&stream=0.sdp?real_stream",
          "rtsp_sub": "user={user}&password={pass}&channel=1&stream=1.sdp?real_stream",
          "backend": "auto",
          "use_main_stream": false
        }
      ]
    }

Valores de `backend`: `auto`, `onvif`, `dvrip`, `form_cgi`, `dahua_cgi`.
Otros campos: `rtsp_port`, `dvrip_port`, `http_port`, `rtsp_udp`,
`invert_pan`, `invert_tilt`, `snap_url`.

**Sólo para el canal `/form`**: si la cámara se mueve en una dirección
equivocada o el foco no responde, los números de orden se pueden cambiar con
`form_commands`. Los valores por defecto son:

    "form_commands": {
      "stop": 0, "up": 1, "down": 2, "left": 3, "right": 4,
      "up_right": 5, "down_right": 6, "down_left": 7, "up_left": 8,
      "iris_open": 9, "iris_close": 10, "focus_near": 11, "focus_far": 12,
      "zoom_in": 13, "zoom_out": 14, "focus_stop": 0
    }

Basta con poner los que cambien. Las fuentes consultadas no coinciden en las
diagonales ni en el foco, así que es probable que haya que tocarlos.

## 5. Configurar el enfoque y OBS

### Enfoque (pestaña Enfoque)

1. Apunta a una escena con detalle y deja la cámara quieta.
2. Pulsa «Calibrar retardo y holgura». Se hace una vez por cámara y se guarda
   en su perfil.
3. Prueba «Cerca» y «Lejos». Si van al revés, marca «Invertir cerca/lejos».
4. Elige el modo de trabajo.

Los valores quedan en `focus` dentro de la cámara en `cameras.json`:

| Campo | Significado | Por defecto |
|---|---|---|
| `mode` | `camera_auto`, `manual`, `one_push`, `software_roi`, `after_move` | `manual` |
| `speed` | Velocidad del foco manual (0–1) | 0.5 |
| `settle_ms` | Espera tras un movimiento antes de reenfocar | 3000 |
| `zoom_settle_ms` | Lo mismo tras un zoom | 6000 |
| `roi_size` | Tamaño de la zona de medida (fracción de la imagen) | 0.25 |
| `invert` | Invertir cerca/lejos | false |
| `latency_ms`, `backlash_ms`, `travel_ms` | Los rellena la calibración; 0 = sin calibrar | 0 |

### OBS: vídeo

1. En Camdalf, pestaña OBS: «Publicar como cámara PipeWire» activado (viene
   así).
2. En OBS: Fuentes → + → «Dispositivo de captura de vídeo (PipeWire)» →
   dispositivo «Camdalf».
3. En Camdalf, el punto de «Vídeo hacia OBS» pasa a verde.

### OBS: control y tally

1. En OBS: Herramientas → Ajustes del servidor WebSocket → activar el
   servidor (puerto 4455) → «Mostrar información de conexión» y copiar la
   contraseña.
2. En Camdalf, pestaña OBS: marcar «Conectar con OBS», pegar la contraseña y
   «Aplicar».
3. «Fuente en OBS» tiene que ser el nombre exacto de la fuente de esta cámara
   en OBS (por defecto «Camdalf»). «Crear la fuente en OBS» la añade sola.
4. En la tabla de escenas, asigna un preset a cada escena que deba mover la
   cámara.

| Campo en `obs` | Significado | Por defecto |
|---|---|---|
| `enabled` | Conectar con el WebSocket | false |
| `host`, `port`, `password` | Servidor WebSocket de OBS | 127.0.0.1, 4455, vacío |
| `pipewire_camera` | Publicar la cámara «Camdalf» | true |
| `source_name` | Fuente que representa la cámara (tally) | Camdalf |
| `scene_presets` | Escena → preset | vacío |
| `block_recall_on_program` | No mover por cambio de escena si la cámara está en directo | true |

## 6. Probar sin cámara

### Pruebas automáticas

    ./build.sh --test

### Cámara simulada con vídeo

Simula una PTZ completa (ONVIF, DVRIP, vídeo RTSP que se mueve y se
desenfoca). Usa `mediamtx`, que está en `tools/mediamtx/` (fuera de git; en
otro equipo se descarga de
<https://github.com/bluenviron/mediamtx/releases>, `linux_amd64`).

    ./sim.sh up        # arranca; imprime puertos y URL RTSP
    ./camdalf          # en Conexión: host 127.0.0.1, ONVIF 8899, admin/admin,
                       # y la URL RTSP impresa como «Ruta principal»
    ./sim.sh down      # para

Para imitar una cámara lenta o limitada:

    ./sim.sh up --latency-ms 150 --camera-delay-ms 100 --no-focus-readback --no-camera-af

`./sim.sh e2e` pasa las pruebas de extremo a extremo (unos 2 minutos).

### Prueba automática del programa

Con el simulador en marcha y una cámara 127.0.0.1 configurada:

    ./camdalf --selftest 40 --lag-runs 5

Conecta, reproduce, mueve, para y mide el retardo. Escribe un resumen JSON y
termina con código 1 si algo falla. Valores de referencia en este equipo con
el simulador: decodificador VAAPI, red → fotograma decodificado ≈ 3 ms,
retardo pulsación → imagen 35–67 ms (mediana 51 ms) a 30 fps.

## 7. Prueba con cámara real

Marca cada punto; lo que falle, anótalo con el canal PTZ que estaba activo.

**Conexión**

- [ ] Conecta y la barra de estado muestra modelo, canal PTZ y RTT.
- [ ] Sale el vídeo.

**Vídeo** (pestaña Diagnóstico)

- [ ] Decodificador: VAAPI.
- [ ] «Red a imagen»: por debajo de 10 ms.
- [ ] Fotogramas clave cada 1 s y sin B-frames.

**Movimiento**

- [ ] Las ocho direcciones y el zoom van hacia donde deben (si no, «Invertir
      pan» / «Invertir tilt» en Conexión, o `form_commands`).
- [ ] Al soltar, la cámara para de inmediato.
- [ ] Desenchufa la red mientras se mueve: la cámara debe parar sola en
      aproximadamente 1 s. Algunas Xiongmai ignoran ese límite por ONVIF; si
      pasa, usa DVRIP.
- [ ] Guardar y llamar presets.

**Retardo por canal** (Diagnóstico → «Prueba de retardo de entrada»)

1. Apunta a algo con detalle y pon 10 repeticiones.
2. Anota mínimo, mediana y máximo.
3. Cambia «Canal PTZ» en Conexión y repite: ONVIF frente a DVRIP en la
   Novatek; ONVIF frente a `/form` en la IPD.
4. Deja fijo el canal con la mediana más baja.

**Enfoque**

- [ ] «Calibrar retardo y holgura» termina sin error.
- [ ] «Enfocar ahora» (Un toque) deja la imagen nítida.
- [ ] «AF por zona»: clic en sujetos a distintas distancias.
- [ ] «Reenfocar tras mover»: llama a varios presets y comprueba que
      reenfoca al llegar.

**OBS**

- [ ] La fuente «Camdalf» muestra el vídeo en OBS.
- [ ] El tally cambia (rojo en programa, verde en vista previa).
- [ ] Al poner una escena en vista previa, la cámara va a su preset.
- [ ] Con la cámara en programa, el cambio de escena no la mueve.

## 8. Si algo falla

| Síntoma | Qué mirar |
|---|---|
| «Decodificando por software» | Arranca con `./camdalf`, sin `--host`, y comprueba el runtime Flatpak |
| H.265 no se ve | Igual que arriba, o cambia la cámara a H.264 |
| El vídeo tarda en salir o se congela tras un corte | Fotogramas clave muy separados: «GOP = fps» en Diagnóstico |
| No conecta | Puerto ONVIF (botón «Detectar»), usuario y contraseña, y que la IP responda |
| No se mueve o va lenta | RTT y «Por qué este canal» en Diagnóstico; fuerza otro canal PTZ |
| Se mueve en dirección equivocada con `/form` | `form_commands` (sección 4) |
| No aparece «Camdalf» en OBS | «Publicar como cámara PipeWire» activado y Camdalf abierto antes de añadir la fuente |
| «Autenticación de OBS fallida» | Copia otra vez la contraseña del servidor WebSocket |
| El AF por software no encuentra el punto | Más luz y detalle en la zona, calibrar, agrandar la zona o «Barrido completo» |
| `--config` no encuentra el fichero | Ponlo dentro del proyecto o en `~/.config/camdalf` |

Para pedir ayuda, adjunta la salida de `RUST_LOG=debug ./camdalf` y lo que
muestra la pestaña Diagnóstico.
