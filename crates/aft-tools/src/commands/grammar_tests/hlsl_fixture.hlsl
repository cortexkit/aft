typedef float4 Color;

struct Fragment {
    Color color : COLOR0;
};

cbuffer Scene {
    Color tint;
    float exposure;
};

namespace Lighting {
    Color applyTint(Color color) {
        return color * tint * exposure;
    }
}

Color shade(Fragment fragment) : SV_Target {
    return Lighting::applyTint(fragment.color);
}
