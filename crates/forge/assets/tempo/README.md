## Tempo Foundry

**Foundry is a blazing fast, portable and modular toolkit for Ethereum application development written in Rust.**

Foundry supports Tempo natively, with no fork needed. It consists of:

- **Forge**: Ethereum testing framework (like Truffle, Hardhat and DappTools).
- **Cast**: Swiss army knife for interacting with EVM smart contracts, sending transactions and getting chain data.

## Documentation

https://book.getfoundry.sh/

## Usage

### Build

```shell
$ forge build
```

### Test

```shell
$ forge test
```

### Format

```shell
$ forge fmt
```

### Gas Snapshots

```shell
$ forge snapshot
```

### Deploy

```shell
$ forge script script/Mail.s.sol:MailScript --rpc-url <your_rpc_url> --private-key <your_private_key>
```

### Cast

```shell
$ cast <subcommand>
```

### Sponsored transfer from an access key

Run a local Tempo node with `anvil --tempo`. In another shell, let a new key spend at most 5
pathUSD for the first dev account, only through `transferWithMemo`, and send a memo transfer whose
fees Anvil's built-in fee payer sponsors. pathUSD has six decimals, so amounts are in base units:
5000000 is 5 pathUSD.

```shell
$ RPC=http://localhost:8545 TOKEN=0x20c0000000000000000000000000000000000000
$ ROOT=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
$ ROOT_KEY=0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
$ KEY=$(cast wallet new --json | jq -r '.data[0].private_key')
$ cast keychain authorize $(cast wallet address $KEY) --enforce-limits --limit $TOKEN:5000000 \
    --scope $TOKEN:transferWithMemo --private-key $ROOT_KEY --rpc-url $RPC
$ cast send $TOKEN "transferWithMemo(address,uint256,bytes32)" \
    0x4242424242424242424242424242424242424242 3000000 $(cast format-bytes32-string invoice-42) \
    --tempo.access-key $KEY --tempo.root-account $ROOT --rpc-url $RPC --sponsor-url $RPC --json
$ cast keychain rl $ROOT $(cast wallet address $KEY) $TOKEN --rpc-url $RPC
```

The receipt's `feePayer` is the sponsor and its `feeToken` is pathUSD. The key has 2 pathUSD
(2000000) left, because sponsored fees do not count against its limit, so sending another 3 pathUSD
fails with `SpendingLimitExceeded`.

### Help

```shell
$ forge --help
$ cast --help
```
