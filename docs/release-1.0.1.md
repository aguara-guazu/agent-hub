# Agent Hub 1.0.1

Corrige un bloqueo en Linux al migrar los datos de 0.15. Cuando Linux impide consultar los archivos abiertos por procesos como `systemd --user` o `ssh-agent`, el Hub ahora comprueba los bloqueos de SQLite en `/proc/locks`. Si otro proceso está usando la base, el Hub te pide que lo cierres antes de reintentar.

## Si 1.0.0 se detuvo al comprobar si tus datos están en uso

**Instalá 1.0.1 a mano.** Si viste el aviso «Revisá el acceso a /proc», el Hub se detuvo antes de iniciar el actualizador automático. Tus datos de 0.15 se conservan.

1. Cerrá Agent Hub y cualquier otra instancia que esté usando la misma base.
2. Descargá la versión que corresponda a tu equipo. Reemplazá la AppImage y dale permiso de ejecución, o instalá el paquete `.deb` sobre el anterior. Conservá la carpeta de datos.
3. Abrí Agent Hub y dejalo abierto mientras actualiza los datos. Si la actualización automática a 1.0.0 quedó pendiente, los agentes pueden tardar hasta 10 minutos en volver a conectarse después de la migración.

| Linux | AppImage | Debian y Ubuntu |
| --- | --- | --- |
| x86_64 | [AgentHub-x86_64.AppImage](https://github.com/aguara-guazu/agent-hub/releases/download/v1.0.1/AgentHub-x86_64.AppImage) | [AgentHub-amd64.deb](https://github.com/aguara-guazu/agent-hub/releases/download/v1.0.1/AgentHub-amd64.deb) |
| ARM64 | [AgentHub-arm64.AppImage](https://github.com/aguara-guazu/agent-hub/releases/download/v1.0.1/AgentHub-arm64.AppImage) | [AgentHub-arm64.deb](https://github.com/aguara-guazu/agent-hub/releases/download/v1.0.1/AgentHub-arm64.deb) |

Si el Hub abre normalmente, podés seguir con el [método de actualización habitual](https://github.com/aguara-guazu/agent-hub/blob/v1.0.1/docs/installation.md). Si venís de 0.15, consultá los [requisitos de espacio y los detalles del respaldo](https://github.com/aguara-guazu/agent-hub/releases/tag/v1.0.0).

Gracias a [@gonferreyra](https://github.com/gonferreyra) por la corrección y las pruebas de la [PR #29](https://github.com/aguara-guazu/agent-hub/pull/29).
