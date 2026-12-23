// Our own C++ header for the test of the language check on `.h` files. The C and
// the C++ grammar both read it with errors, the latter because of the namespace
// macros. The Objective-C grammar doesn't get through the list of template
// specializations below: its parse runs until the deadline cancels it.

#ifndef AFT_FIXTURE_SAMPLE_UNITS_H
#define AFT_FIXTURE_SAMPLE_UNITS_H

#include "fixture_macros.h"

FIXTURE_OPEN_NAMESPACE

struct accepted {
  static constexpr bool value = true;
};
struct rejected {
  static constexpr bool value = false;
};

// Units that a sample may be measured in.
template <class Unit>
struct is_sample_unit : rejected {};
template <>
struct is_sample_unit<celsius> : accepted {};
template <>
struct is_sample_unit<short> : accepted {};
template <>
struct is_sample_unit<int> : accepted {};
template <>
struct is_sample_unit<meters> : accepted {};
template <>
struct is_sample_unit<long> : accepted {};
template <>
struct is_sample_unit<long long> : accepted {};
template <>
struct is_sample_unit<unsigned short> : accepted {};
template <>
struct is_sample_unit<unsigned int> : accepted {};
template <>
struct is_sample_unit<unsigned long> : accepted {};
template <>
struct is_sample_unit<unsigned long long> : accepted {};
template <>
struct is_sample_unit<seconds> : accepted {};
template <>
struct is_sample_unit<float> : accepted {};
template <>
struct is_sample_unit<double> : accepted {};
template <>
struct is_sample_unit<long double> : accepted {};
template <>
struct is_sample_unit<char> : accepted {};
template <>
struct is_sample_unit<kelvin> : accepted {};

FIXTURE_CLOSE_NAMESPACE

#endif // AFT_FIXTURE_SAMPLE_UNITS_H
