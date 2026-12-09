# Entrada a la red

No hay un nombre público que lleve a esta computadora. El dominio no resuelve a una IP alcanzable, y el proyecto no usa un túnel para fingirlo.

Quien entra desde otra máquina clona el repositorio:

```bash
git clone https://github.com/rsc-chain/rsc_chain.git
```

Después arranca `rsc-node` con el mismo `network-id`, el mismo `chain-id` y el `--peer` del nodo que ya está en la red. En la red local ese nodo escucha el puerto 9000. Ligar y minar se hace por HTTP contra la IP de ese nodo, puerto 8880, en `/community/link` y `/mobile/mine`.
