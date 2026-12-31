# Desarrollo por módulos

La unidad de trabajo es una función del producto. Un módulo puede aportar una pantalla React, rutas del core, herramientas para los agentes y tareas en otro proceso. Los crates de Rust delimitan los procesos y las dependencias de compilación. El identificador del módulo une sus partes a través de esos crates.

## Dónde trabajar

| Módulo | Identificador | Implementación principal, dentro de `rust/crates` |
| --- | --- | --- |
| Conexiones a servicios | `connections` | `hub-memory/src/connectors`, incluidas las rutas, las herramientas y los trabajos de sincronización |
| [Asistentes residentes](asistentes.md) | `assistants` | `hub-memory/src/assistants` para el reloj, fuentes, chat y microtareas, cliente de terminal en `hub-core/src/assistants_client.rs` y avisos en `hub-desktop/src/modules/assistants.rs` |
| Agentes | `agents` | `hub-memory/src/agents` para chat, equipos y cuotas de uso, `hub-fleet` para los procesos de los equipos y `hub-daemon` para los clientes |
| Proyectos y memoria | `memory` | `hub-memory/src/projects`, incluidas las rutas, las herramientas, la búsqueda y los trabajos de inferencia |
| Servidores MCP | `mcp` | `hub-core/src/catalog` y `hub-core/src/routes` para el catálogo, `hub-gateway` para el servidor que ven los agentes y `hub-mcp` para el transporte |
| Skills | `skills` | `hub-core/src/catalog` y `hub-core/src/routes` para el catálogo, `hub-daemon/src/external_skills.rs` para la sincronización y `hub-memory/src/skills` para la referencia que leen los agentes |
| Transcripciones y multimedia | `transcriptions` | `hub-memory/src/transcriptions` para el procesamiento, `hub-infer` y `hub-models` para los modelos locales, y `hub-desktop/src/modules/transcriptions` y `hub-capture` para la captura |
| Cronjobs y automatizaciones | `schedules` | `hub-memory/src/schedules` para las rutas y el reloj, `hub-desktop/src/modules/schedules` para avisos y reanudación, `hub-core/src/effects` para los efectos |
| Proyectos compartidos | `sharing` | `hub-memory/src/sharing` e `interhub`, publicaciones, y `hub-net` para el transporte entre hubs |

Cada identificador tiene una declaración en `rust/crates/hub-contracts/src/modules.rs`. Ahí viven la clave de persistencia, los destinos, las rutas HTTP, las operaciones, las familias de trabajos y las dependencias del módulo. En `frontend/src/modules/<id>/index.ts` se registran sus vistas y su sección de Ajustes. General y Sistema pertenecen a la aplicación que aloja los módulos.

Los puntos de entrada reúnen las partes que corren en el mismo proceso. En `hub-memory`, cada módulo implementa el trait `Module` de `src/module.rs` con sus rutas y herramientas, `src/service` valida permisos y las despacha, y `src/jobs` administra la cola, los reintentos y la cancelación. `hub-core/src/assembly.rs` arma el servicio con todos los módulos. Los esquemas de las herramientas, las consultas y el código que ejecuta cada trabajo viven en la carpeta responsable. En el escritorio, `hub-desktop/src/lifecycle.rs` conecta los módulos con el ciclo de vida del proceso y `hub-app` con las ventanas.

Por ejemplo, para cambiar qué ocurre al detener una grabación, empezá en `hub-desktop/src/modules/transcriptions/take.rs`. La recepción del audio y su procesamiento están en `hub-memory/src/transcriptions`. Los controles de Ajustes están en `frontend/src/modules/transcriptions`.

## Cómo agregar o cambiar una función

1. Elegí el módulo dueño del comportamiento. Guardá sus pantallas y controles en su carpeta. Mantené las operaciones de dominio junto a sus validaciones y usá contratos acotados para pedir servicios a otro módulo.
2. Si creás un módulo, agregá su declaración a `MODULES`, sus vistas a `moduleViews` y las etiquetas en español e inglés. Un módulo sin pantalla principal también tiene sección de Ajustes. Conservá los enlaces históricos al mover controles.
3. Para una ruta o herramienta nueva, declarala en el módulo que la ejecuta. Cuando un solo endpoint despacha varias operaciones, comprobá el módulo después de identificar la operación. Para un trabajo nuevo, declará su tipo y revisá el punto donde el worker lo reclama.
4. Considerá también el arranque, los temporizadores, los reintentos, la sincronización de clientes y los efectos externos. Una dependencia específica se comprueba antes de ejecutar ese trabajo. Por ejemplo, un recordatorio personal con entrega local puede correr con Proyectos y memoria apagado.
5. Probá el cambio desde su entrada pública, con datos existentes y con otro módulo en uso. Verificá también el enlace directo, la reactivación después de reiniciar y, si hay colas, que encender el módulo conserve los trabajos válidos.

## Qué pasa al apagar

El dueño local guarda la preferencia mediante `PUT /api/modules/:id`. La consola lee `GET /api/modules`. El core conserva el valor en SQLite y actualiza los procesos interesados. La ausencia de un valor equivale al estado inicial activo. En un core remoto multiusuario, el estado de la instalación es de solo lectura para las sesiones de las organizaciones. El interruptor de Cronjobs reutiliza la preferencia histórica de Automatizaciones. Las preferencias más específicas de colaboración, grabación, permisos por cliente y fuentes individuales se conservan.

La sección de Ajustes del módulo sigue disponible para volver a activarlo. La política de los clientes sincronizados refleja el cambio en su snapshot. Los trabajos de importación y multimedia que escriben en memoria esperan en la cola cuando una dependencia está apagada. Un cronjob que necesita un módulo apagado registra la ocurrencia omitida con el motivo y conserva su programación. La red de proyectos compartidos necesita Proyectos y memoria. El escritorio puede finalizar una captura ya iniciada y preservar el archivo.

La sesión, el almacenamiento común, los diagnósticos, las actualizaciones y la pantalla de Ajustes forman parte del núcleo. La disponibilidad de la base de almacenamiento es independiente de que estén habilitadas las funciones de Proyectos y memoria. Los servicios pueden usarla para sus propias tablas.

## Verificación

Las pruebas comparan con la última versión en TypeScript. Desde la raíz, instalá las dependencias con `npm ci` y prepará esa versión una vez con `npm run reference`, que la compila en `.reference`. Ejecutá `npm run test:module -- <identificador>` con el identificador de la tabla. Por ejemplo, `npm run test:module -- transcriptions` cubre la captura de escritorio y el procesamiento en memoria. Al crear una suite del módulo, incluí su ruta en `scripts/test-module.mjs` si todavía no coincide con ninguno de sus filtros.

Para verificar el contrato entre módulos ejecutá, dentro de `rust`, `cargo test -p hub-core --test server both_servers_switch_every_module`. El cierre de un cambio transversal incluye `npm run typecheck`, `npm run lint` y `npm test`.
