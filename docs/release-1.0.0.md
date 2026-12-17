# Agent Hub 1.0.0

**Mac con procesador Intel.** Aunque Ajustes muestre una nueva versión, la última compatible con Intel es [Agent Hub 0.15.12 para Mac Intel](https://github.com/aguara-guazu/agent-hub/releases/download/v0.15.12/AgentHub-x64.dmg). En macOS, 1.0.0 solo está disponible para Apple Silicon.

Agent Hub reorganiza la memoria local para que la búsqueda consulte índices en lugar de recorrer toda la base. También reduce las consultas en segundo plano cuando no hay trabajo pendiente. En Ajustes, los respaldos `.ahb` reúnen las bases de datos, los archivos originales y las grabaciones finalizadas. Se pueden restaurar desde un archivo local.

## Cómo recibir la actualización

- Con las actualizaciones automáticas activadas, Agent Hub busca la versión nueva al abrirse y cada seis horas. Puede instalarla en macOS con Apple Silicon, Windows con instalador y Linux con AppImage si tiene permisos de escritura.
- Si usás el ZIP portable de Windows o el paquete `.deb` de Linux, descargá el archivo de tu arquitectura e instalalo a mano. Consultá la [guía de instalación](https://github.com/aguara-guazu/agent-hub/blob/main/docs/installation.md).
- En Linux ARM64, si la AppImage indica que falta `libz.so`, en Debian podés ejecutar `sudo apt install zlib1g-dev` y volver a abrirla. También podés usar [AgentHub-arm64.deb](https://github.com/aguara-guazu/agent-hub/releases/download/v1.0.0/AgentHub-arm64.deb).

## Primer arranque después de actualizar

Si ya hay una base de memoria de 0.15, aparece **Actualizando tus datos…** con la etapa en curso, el tiempo transcurrido y una estimación de lo que falta. Hay que dejar la aplicación abierta. Las consultas de los agentes se reanudan cuando termina la actualización.

- El Hub trabaja sobre una copia, crea y verifica un respaldo antes de migrarla y comprueba la integridad de la nueva base antes de usarla. Conserva temporalmente la base anterior (`memory.sqlite`) y el respaldo previo. A partir de ese momento escribe en `memory-v1.sqlite`.
- Como referencia, en una actualización de 0.15.12 en macOS con Apple Silicon, la migración tardó **6 min 23 s**. La base pasó de 5,0 a 4,1 GiB y el índice de texto completo contenía tantos documentos como entidades había en la memoria (78 871). Son mediciones del registro de migración de Agent Hub del 16 de diciembre de 2026. El tiempo y el tamaño final dependen del equipo y de los datos.
- El espacio libre necesario supera el tamaño de la base. Para una base de 5 GiB, el cálculo inicial parte de unos **29 GiB libres** y aumenta según las demás bases, los cambios pendientes, los originales y las grabaciones. La copia de trabajo, el respaldo y los archivos temporales pueden coexistir. Si falta espacio, el Hub indica cuánto hay que liberar.
- Si la actualización se interrumpe, la base anterior se conserva. Después de resolver el problema indicado en pantalla, **Reintentar** vuelve a iniciar el proceso.

## Límites conocidos

- La restauración de un respaldo admite hasta 8 GiB por archivo y 64 GiB en total antes de la compresión.
- **Volver a 0.15.12 es manual.** Podés hacerlo durante los 30 días posteriores a la actualización, salvo que antes elijas **Borrar ahora** en **Ajustes → Sistema**. Desinstalá Agent Hub sin borrar la carpeta de datos y reinstalá [Agent Hub 0.15.12](https://github.com/aguara-guazu/agent-hub/releases/tag/v0.15.12). Esa versión abre `memory.sqlite` tal como quedó al actualizar. Los cambios que hiciste en 1.x no aparecen ahí. Para quedarte en 0.15.12, desactivá **Actualizaciones automáticas** en **Ajustes → General**.
- Desde tres días antes del vencimiento, vas a ver un aviso en **Inicio → Pendientes** y en **Ajustes → Sistema**. El borrado automático se posterga hasta que hayan pasado al menos 72 horas desde que el aviso quedó a la vista. Si dejás la app abierta con la ventana oculta, ese tiempo todavía no empieza a correr.
- Si hacés cambios en 0.15.12 y volvés a actualizar antes de que se borre el respaldo, Agent Hub migra de nuevo los datos de 0.15. Guarda la base anterior de 1.x con fecha y reinicia el plazo de 30 días para esa base y los respaldos de la actualización.
- Si falla esa nueva migración, seguís con los datos de 1.x. Agent Hub conserva el respaldo y te avisa en **Ajustes → Sistema**.
- Después de borrar el respaldo, si reinstalás 0.15.12 y se crea otro archivo `memory.sqlite`, Agent Hub 1.x lo deja intacto y sigue usando sus propios datos. Los cambios de ese archivo ya no se migran.
