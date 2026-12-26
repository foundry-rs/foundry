// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

// A small lending market with the shape of common DeFi projects: contracts behind proxies, nested
// mappings of packed structs, fixed-point math, signatures, events and custom errors.
// `.github/scripts/pgo.sh` runs it to train the release builds of `forge test` and `forge coverage`.

library Math {
    uint256 internal constant WAD = 1e18;

    error Overflow();

    function mulDiv(uint256 x, uint256 y, uint256 d, bool up) internal pure returns (uint256 z) {
        assembly ("memory-safe") {
            let mm := mulmod(x, y, not(0))
            let p0 := mul(x, y)
            let p1 := sub(sub(mm, p0), lt(mm, p0))
            if or(p1, iszero(d)) {
                mstore(0, 0x35278d12)
                revert(28, 4)
            }
            z := add(div(p0, d), and(up, gt(mod(p0, d), 0)))
        }
    }

    function wadPow(uint256 base, uint256 n) internal pure returns (uint256 result) {
        result = n % 2 == 0 ? WAD : base;
        for (n /= 2; n != 0; n /= 2) {
            base = mulDiv(base, base, WAD, false);
            if (n % 2 != 0) result = mulDiv(result, base, WAD, false);
        }
    }

    function toUint128(uint256 x) internal pure returns (uint128) {
        if (x > type(uint128).max) revert Overflow();
        return uint128(x);
    }
}

contract Token {
    event Transfer(address indexed from, address indexed to, uint256 amount);
    event Approval(address indexed owner, address indexed spender, uint256 amount);

    error InsufficientBalance(address owner, uint256 balance, uint256 needed);
    error InvalidSignature();

    string public name;
    uint256 public totalSupply;
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    mapping(address => uint256) public nonces;

    constructor(string memory name_) {
        name = name_;
    }

    function mint(address to, uint256 amount) external {
        totalSupply += amount;
        balanceOf[to] += amount;
        emit Transfer(address(0), to, amount);
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        emit Approval(msg.sender, spender, amount);
        return true;
    }

    function permitHash(address owner, address spender, uint256 amount) public view returns (bytes32) {
        bytes32 domain = keccak256(abi.encode(keccak256(bytes(name)), block.chainid, address(this)));
        bytes32 structHash = keccak256(abi.encode(owner, spender, amount, nonces[owner]));
        return keccak256(abi.encodePacked("\x19\x01", domain, structHash));
    }

    function permit(address owner, address spender, uint256 amount, uint8 v, bytes32 r, bytes32 s) external {
        if (ecrecover(permitHash(owner, spender, amount), v, r, s) != owner) revert InvalidSignature();
        nonces[owner]++;
        allowance[owner][spender] = amount;
        emit Approval(owner, spender, amount);
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        _transfer(msg.sender, to, amount);
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        uint256 allowed = allowance[from][msg.sender];
        if (allowed != type(uint256).max) allowance[from][msg.sender] = allowed - amount;
        _transfer(from, to, amount);
        return true;
    }

    function _transfer(address from, address to, uint256 amount) internal {
        uint256 balance = balanceOf[from];
        if (balance < amount) revert InsufficientBalance(from, balance, amount);
        unchecked {
            balanceOf[from] = balance - amount;
            balanceOf[to] += amount;
        }
        emit Transfer(from, to, amount);
    }
}

contract Oracle {
    mapping(address => uint256) public price;

    function set(address token, uint256 value) external {
        price[token] = value;
    }
}

contract Proxy {
    address immutable implementation;

    constructor(address implementation_) {
        implementation = implementation_;
    }

    fallback() external payable {
        address target = implementation;
        assembly {
            calldatacopy(0, 0, calldatasize())
            let ok := delegatecall(gas(), target, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            switch ok
            case 0 { revert(0, returndatasize()) }
            default { return(0, returndatasize()) }
        }
    }
}

contract Market {
    using Math for uint256;

    struct Params {
        address asset;
        address collateral;
        address oracle;
        uint256 lltv;
    }

    struct State {
        uint128 supplied;
        uint128 supplyShares;
        uint128 borrowed;
        uint128 borrowShares;
        uint64 updated;
    }

    struct Position {
        uint256 supplyShares;
        uint128 borrowShares;
        uint128 collateral;
    }

    event Accrued(bytes32 indexed id, uint256 interest);
    event Supplied(bytes32 indexed id, address indexed user, uint256 assets, uint256 shares);
    event Borrowed(bytes32 indexed id, address indexed user, uint256 assets, uint256 shares);
    event Liquidated(bytes32 indexed id, address indexed user, uint256 repaid, uint256 seized);

    error Unhealthy(bytes32 id, address user);
    error Healthy();
    error NotCreated();

    mapping(bytes32 => State) public state;
    mapping(bytes32 => mapping(address => Position)) public position;

    function id(Params memory params) public pure returns (bytes32) {
        return keccak256(abi.encode(params));
    }

    function create(Params memory params) external {
        state[id(params)].updated = uint64(block.timestamp);
    }

    function accrue(Params memory params) public returns (bytes32 key) {
        key = id(params);
        State storage s = state[key];
        if (s.updated == 0) revert NotCreated();
        uint256 elapsed = block.timestamp - s.updated;
        if (elapsed == 0) return key;
        if (s.borrowed != 0) {
            uint256 utilization = uint256(s.borrowed).mulDiv(Math.WAD, s.supplied, false);
            uint256 growth = (Math.WAD + utilization / 1e9).wadPow(elapsed);
            uint256 interest = uint256(s.borrowed).mulDiv(growth - Math.WAD, Math.WAD, false);
            s.borrowed += interest.toUint128();
            s.supplied += interest.toUint128();
            emit Accrued(key, interest);
        }
        s.updated = uint64(block.timestamp);
    }

    function supply(Params memory params, uint256 assets) external returns (uint256 shares) {
        bytes32 key = accrue(params);
        State storage s = state[key];
        shares = assets.mulDiv(uint256(s.supplyShares) + 1e6, uint256(s.supplied) + 1, false);
        position[key][msg.sender].supplyShares += shares;
        s.supplyShares += shares.toUint128();
        s.supplied += assets.toUint128();
        emit Supplied(key, msg.sender, assets, shares);
        Token(params.asset).transferFrom(msg.sender, address(this), assets);
    }

    function withdraw(Params memory params, uint256 shares) external returns (uint256 assets) {
        bytes32 key = accrue(params);
        State storage s = state[key];
        assets = shares.mulDiv(uint256(s.supplied) + 1, uint256(s.supplyShares) + 1e6, false);
        position[key][msg.sender].supplyShares -= shares;
        s.supplyShares -= shares.toUint128();
        s.supplied -= assets.toUint128();
        require(s.borrowed <= s.supplied, "insufficient liquidity");
        Token(params.asset).transfer(msg.sender, assets);
    }

    function supplyCollateral(Params memory params, uint256 assets) external {
        bytes32 key = accrue(params);
        position[key][msg.sender].collateral += assets.toUint128();
        Token(params.collateral).transferFrom(msg.sender, address(this), assets);
    }

    function borrow(Params memory params, uint256 assets) external returns (uint256 shares) {
        bytes32 key = accrue(params);
        State storage s = state[key];
        shares = assets.mulDiv(uint256(s.borrowShares) + 1e6, uint256(s.borrowed) + 1, true);
        position[key][msg.sender].borrowShares += shares.toUint128();
        s.borrowShares += shares.toUint128();
        s.borrowed += assets.toUint128();
        if (!healthy(params, msg.sender)) revert Unhealthy(key, msg.sender);
        require(s.borrowed <= s.supplied, "insufficient liquidity");
        emit Borrowed(key, msg.sender, assets, shares);
        Token(params.asset).transfer(msg.sender, assets);
    }

    function repay(Params memory params, address user, uint256 shares) external returns (uint256 assets) {
        bytes32 key = accrue(params);
        assets = _repay(key, user, shares);
        Token(params.asset).transferFrom(msg.sender, address(this), assets);
    }

    function liquidate(Params memory params, address user, uint256 shares) external returns (uint256 seized) {
        bytes32 key = accrue(params);
        if (healthy(params, user)) revert Healthy();
        uint256 assets = _repay(key, user, shares);
        seized = assets.mulDiv(1.05e18, Oracle(params.oracle).price(params.collateral), false);
        Position storage p = position[key][user];
        if (seized > p.collateral) seized = p.collateral;
        p.collateral -= seized.toUint128();
        emit Liquidated(key, user, assets, seized);
        Token(params.collateral).transfer(msg.sender, seized);
        Token(params.asset).transferFrom(msg.sender, address(this), assets);
    }

    function healthy(Params memory params, address user) public view returns (bool) {
        bytes32 key = id(params);
        Position storage p = position[key][user];
        if (p.borrowShares == 0) return true;
        State storage s = state[key];
        uint256 debt = uint256(p.borrowShares).mulDiv(uint256(s.borrowed) + 1, uint256(s.borrowShares) + 1e6, true);
        uint256 value = uint256(p.collateral).mulDiv(Oracle(params.oracle).price(params.collateral), Math.WAD, false);
        return value.mulDiv(params.lltv, Math.WAD, false) >= debt;
    }

    function _repay(bytes32 key, address user, uint256 shares) internal returns (uint256 assets) {
        State storage s = state[key];
        assets = shares.mulDiv(uint256(s.borrowed) + 1, uint256(s.borrowShares) + 1e6, true);
        if (assets > s.borrowed) assets = s.borrowed;
        position[key][user].borrowShares -= shares.toUint128();
        s.borrowShares -= shares.toUint128();
        s.borrowed -= assets.toUint128();
    }
}

abstract contract MarketFixture is Test {
    Token asset;
    Token collateral;
    Oracle oracle;
    Market market;
    Market.Params params;
    bytes32 key;
    address lender = address(0x1001);
    address[] borrowers;

    function deploy() internal {
        asset = new Token("Asset");
        collateral = new Token("Collateral");
        oracle = new Oracle();
        market = Market(address(new Proxy(address(new Market()))));
        params = Market.Params(address(asset), address(collateral), address(oracle), 0.8e18);
        key = market.id(params);
        oracle.set(address(collateral), 1e18);
        market.create(params);
        for (uint160 i; i < 3; i++) {
            borrowers.push(address(0x2001 + i));
            fund(borrowers[i]);
        }
        fund(lender);
        vm.prank(lender);
        market.supply(params, 1e27);
    }

    function fund(address user) internal {
        vm.label(user, "user");
        asset.mint(user, 1e30);
        collateral.mint(user, 1e30);
        vm.startPrank(user);
        asset.approve(address(market), type(uint256).max);
        collateral.approve(address(market), type(uint256).max);
        vm.stopPrank();
    }

    function clamp(uint256 x, uint256 min, uint256 max) internal pure returns (uint256) {
        return x >= min && x <= max ? x : min + x % (max - min + 1);
    }

    function open(address user, uint256 amount, uint256 ltv) internal returns (uint256 borrowed) {
        amount = clamp(amount, 1e6, 1e24);
        borrowed = amount * clamp(ltv, 1, 79) / 100;
        vm.startPrank(user);
        market.supplyCollateral(params, amount);
        market.borrow(params, borrowed);
        vm.stopPrank();
    }

    function debt(address user) internal view returns (uint128 shares) {
        (, shares,) = market.position(key, user);
    }
}

contract MarketTest is MarketFixture {
    function setUp() public {
        deploy();
    }

    function testFuzz_borrow_and_repay(uint256 amount, uint256 ltv, uint32 time, uint8 who) public {
        address user = borrowers[who % borrowers.length];
        uint256 before = asset.balanceOf(user);
        uint256 borrowed = open(user, amount, ltv);
        assertEq(asset.balanceOf(user), before + borrowed);
        vm.warp(block.timestamp + time % 365 days);
        uint256 shares = debt(user);
        vm.prank(user);
        uint256 repaid = market.repay(params, user, shares);
        assertGe(repaid, borrowed);
        assertEq(uint256(debt(user)), 0);
    }

    function testFuzz_liquidate(uint256 amount, uint256 ltv, uint256 price, uint256 part) public {
        address user = borrowers[0];
        open(user, amount, ltv);
        oracle.set(address(collateral), clamp(price, 0.01e18, 2e18));
        uint256 owed = debt(user);
        uint256 shares = clamp(part, 1, owed);
        bool healthy = market.healthy(params, user);
        if (healthy) vm.expectRevert(Market.Healthy.selector);
        vm.prank(lender);
        market.liquidate(params, user, shares);
        assertEq(uint256(debt(user)), healthy ? owed : owed - shares);
    }

    function testFuzz_unhealthy_borrow_reverts(uint256 amount, uint256 extra) public {
        address user = borrowers[1];
        amount = clamp(amount, 1e6, 1e24);
        vm.startPrank(user);
        market.supplyCollateral(params, amount);
        uint256 borrowed = amount * 8 / 10 + clamp(extra, 2, 1e24);
        vm.expectRevert(abi.encodeWithSelector(Market.Unhealthy.selector, key, user));
        market.borrow(params, borrowed);
        vm.stopPrank();
    }

    function testFuzz_permit(uint256 privateKey, uint256 amount) public {
        privateKey = clamp(privateKey, 1, type(uint128).max);
        address owner = vm.addr(privateKey);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(privateKey, asset.permitHash(owner, address(this), amount));
        vm.expectEmit(address(asset));
        emit Token.Approval(owner, address(this), amount);
        asset.permit(owner, address(this), amount, v, r, s);
        assertEq(asset.allowance(owner, address(this)), amount);
    }

    function testFuzz_supply_and_withdraw(uint96[8] memory amounts, uint32 time) public {
        open(borrowers[0], 1e24, 70);
        uint256 total;
        for (uint256 i; i < amounts.length; i++) {
            vm.prank(borrowers[i % borrowers.length]);
            total += market.supply(params, amounts[i]);
            skip(time % 1 days);
        }
        for (uint256 i; i < borrowers.length; i++) {
            (uint256 shares,,) = market.position(key, borrowers[i]);
            vm.prank(borrowers[i]);
            market.withdraw(params, shares);
            total -= shares;
        }
        assertEq(total, 0);
    }

    function test_storage_cheatcodes() public {
        uint256 snapshotId = vm.snapshotState();
        vm.record();
        asset.mint(lender, 1);
        (bytes32[] memory reads, bytes32[] memory writes) = vm.accesses(address(asset));
        assertEq(reads.length, 4);
        vm.store(address(asset), writes[1], bytes32(uint256(5)));
        assertEq(uint256(vm.load(address(asset), writes[1])), asset.balanceOf(lender));
        vm.revertToState(snapshotId);
        vm.mockCall(address(oracle), abi.encodeCall(oracle.price, (address(collateral))), abi.encode(1));
        assertEq(oracle.price(address(collateral)), 1);
    }

    function skip(uint256 time) internal {
        vm.warp(block.timestamp + time);
    }
}

contract MarketHandler is MarketFixture {
    uint256 public calls;

    constructor() {
        deploy();
    }

    function borrow(uint256 who, uint256 amount, uint256 ltv) external {
        open(borrowers[who % borrowers.length], amount, ltv);
        calls++;
    }

    function repay(uint256 who, uint256 part) external {
        address user = borrowers[who % borrowers.length];
        uint256 shares = debt(user);
        if (shares == 0) return;
        vm.prank(user);
        market.repay(params, user, clamp(part, 1, shares));
        calls++;
    }

    function supply(uint256 who, uint256 amount) external {
        vm.prank(borrowers[who % borrowers.length]);
        market.supply(params, clamp(amount, 1, 1e24));
        calls++;
    }

    function withdraw(uint256 who, uint256 part) external {
        address user = borrowers[who % borrowers.length];
        (uint256 shares,,) = market.position(key, user);
        if (shares == 0) return;
        vm.prank(user);
        market.withdraw(params, clamp(part, 1, shares));
        calls++;
    }

    function warp(uint256 time) external {
        vm.warp(block.timestamp + clamp(time, 1, 1 days));
    }

    function totals() external returns (uint256 supplied, uint256 borrowed, uint256 held, uint256 shares) {
        uint256 supplyShares;
        (uint128 s, uint128 total, uint128 b,,) = market.state(key);
        (shares,,) = market.position(key, lender);
        for (uint256 i; i < borrowers.length; i++) {
            (supplyShares,,) = market.position(key, borrowers[i]);
            shares += supplyShares;
        }
        assertEq(shares, total);
        return (s, b, asset.balanceOf(address(market)), shares);
    }
}

contract MarketInvariantTest is Test {
    MarketHandler handler;

    function setUp() public {
        handler = new MarketHandler();
    }

    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(handler);
    }

    /// forge-config: default.invariant.runs = 32
    /// forge-config: default.invariant.depth = 64
    function invariant_market_is_solvent() public {
        (uint256 supplied, uint256 borrowed, uint256 held,) = handler.totals();
        assertGe(supplied, borrowed);
        assertGe(held + borrowed, supplied);
    }
}
