contract UsingExampleContract {
    using UsingExampleLibrary for *;
    using UsingExampleLibrary for uint256;
    using Example.UsingExampleLibrary for uint256;
    using {M.g, M.f} for uint256;
    using UsingExampleLibrary for uint256 global;
    using {
        These,
        Are,
        MultipleLibraries,
        ThatNeedToBePut,
        OnSeparateLines
    } for uint256;
    using {
        This
            .isareally
            .longmember
            .access
            .expression
            .that
            .needs
            .to
            .besplit
            .into
            .lines
    } for uint256;
    using {and as &, or as |, xor as ^, cpl as ~} for Bitmap global;
    using {
        eq as ==,
        ne as !=,
        lt as <,
        lte as <=,
        gt as >,
        gte as >=
    } for Bitmap global;
    using UsingExampleLibrary for mapping(
        address owner => mapping(address spender => uint256 allowance)
    );
    using EnumerableMapUpgradeable for EnumerableMapUpgradeable
        .UintToAddressMap;
    using UsingExampleLibrary for /* c1 */ mapping(
        address owner => mapping(address spender => uint256 allowance)
    );
    using UsingExampleLibrary for /* c1 */ mapping(address => uint256);
    using UsingExampleLibrary for mapping(
        address owner => mapping(address spender => uint256 allowance)
    )[];
}

using UsingExampleLibrary for mapping(
    address owner => mapping(address spender => uint256 allowance)
);
using UsingExampleLibrary for /* c1 */ mapping(
    address owner => mapping(address spender => uint256 allowance)
);
using UsingExampleLibrary for mapping(
    address owner => mapping(address spender => uint256 allowance)
)[];
using {add, sub} for /**
                      * d
                      */ mapping(address => uint256);
using {add, sub} for /* a
                     b */ mapping(address => uint256);
using {
    addLiquidity,
    removeLiquidity,
    swapExactTokens,
    quoteExact
} for /* note */ mapping(address => uint256);
using {add, sub} for /* a */ /* b
                             c */ mapping(address => uint256);
