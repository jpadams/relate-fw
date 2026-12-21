set(includes "include")

# Local copy of espressif/esp_flash_dispatcher 1.0.3 (idf-extra-components
# c7e5992f), changed only to add WHOLE_ARCHIVE: esp-idf-sys's build links
# ESP-IDF without a main component that references the dispatcher, so the
# linker would otherwise never pull in the __wrap_* definitions that the
# --wrap flags below point every flash call at.
idf_component_register(WHOLE_ARCHIVE
                       SRCS "esp_flash_dispatcher.c"
                       INCLUDE_DIRS ${includes}
                       PRIV_REQUIRES "spi_flash" "freertos" "esp_system"
                       )

set(WRAP_FUNCTIONS
    esp_flash_write
    esp_flash_erase_region
    esp_flash_read
    esp_flash_erase_chip
    esp_flash_write_encrypted
    spi_flash_mmap
    spi_flash_munmap)

foreach(wrap ${WRAP_FUNCTIONS})
    target_link_libraries(${COMPONENT_LIB} INTERFACE "-Wl,--wrap=${wrap}")
endforeach()
