.PHONY: rpc-check node-start network-status registry-check

rpc-check:
	powershell -NoProfile -ExecutionPolicy Bypass -File scripts/rpc-check.ps1

node-start:
	powershell -NoProfile -ExecutionPolicy Bypass -File scripts/node-start.ps1

network-status:
	powershell -NoProfile -ExecutionPolicy Bypass -File scripts/network-status.ps1

registry-check:
	powershell -NoProfile -ExecutionPolicy Bypass -File scripts/registry-check.ps1
