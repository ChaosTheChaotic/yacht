cmake_minimum_required(VERSION 3.21)
project(yacht-qt-plugin LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 REQUIRED COMPONENTS Core Gui Network)

qt_add_plugin(yacht_generic PLUGIN_TYPE generic CLASS_NAME YachtPlugin)
target_sources(yacht_generic PRIVATE yacht_plugin.cc)
target_link_libraries(yacht_generic PRIVATE Qt6::Core Qt6::Gui Qt6::Network)

# Qt matches the plugin by the yacht key in yacht.json, but it must sit in a
# generic/ directory on QT_PLUGIN_PATH
install(TARGETS yacht_generic LIBRARY DESTINATION lib/qt-6/plugins/generic)
